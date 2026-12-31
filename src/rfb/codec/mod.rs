mod color;
mod h264;
mod stream;
mod tight;
mod zrle;

use super::framebuffer::{Batch, Framebuffer};
use super::memory::{Buffer, PayloadRead};
use super::protocol::{Compression, FrameRequest, Image, Rectangle};
use super::{RfbResult, VncError};
use bytes::Buf;
use tokio::io::AsyncReadExt;

pub(super) enum Path<'a> {
    Ordered(&'a (dyn Fn(FrameRequest) + Sync)),
    Media,
    Preview,
    Replay,
}

impl Path<'_> {
    fn begin(&self, fb: &mut Framebuffer, rect: Rectangle, count: u16) -> RfbResult<()> {
        use self::Image::{Overlay, Planar};
        use Rectangle::{Copy, Image, Page};
        let batch = match (self, rect) {
            (Self::Replay, Copy { .. }) => Batch::Direct,
            (Self::Replay, _) => return Err(VncError::InvalidImageData),
            (_, Image(Overlay(..))) if count == 1 => return Ok(()),
            (Self::Preview, Image(Planar(_))) if count == 1 => Batch::Preview,
            (Self::Preview, _) => return Err(VncError::InvalidImageData),
            (_, Page(page)) if count > 1 => Batch::Page(page),
            (_, Page(_)) => return Err(VncError::InvalidImageData),
            _ => Batch::Direct,
        };
        fb.begin(batch, count)
    }

    async fn read(
        &self,
        frame: &mut Framebuffer,
        input: &mut impl PayloadRead,
        index: u16,
        count: u16,
    ) -> RfbResult<Rectangle> {
        use self::Image::{Overlay, ResetVideo, Video, Zrle};
        use Rectangle::*;
        let rect = Rectangle::read(input, frame.size).await?;
        if index == 0 {
            self.begin(frame, rect, count)?;
        }
        let valid = match rect {
            Page(_) => index == 0,
            Copy { .. } => matches!(frame.batch, Batch::Direct),
            Image(Overlay(..)) => count == 1,
            Image(Zrle(..)) => matches!(self, Self::Ordered(_)),
            Image(Video(_)) => {
                matches!(frame.batch, Batch::Direct) && !matches!(self, Self::Replay)
            }
            DesktopSize(_) | LastRect | Empty | Image(ResetVideo) => {
                matches!((self, frame.batch), (Self::Ordered(_), Batch::Direct))
            }
            Image(_) => true,
        };
        valid.then_some(rect).ok_or(VncError::InvalidImageData)
    }
}

struct Streams {
    tight: [stream::Inflater; 4],
    zrle: stream::Inflater,
}

#[derive(Default)]
struct Scratch {
    payload: Buffer,
    filtered: Buffer,
}

pub(super) struct Codecs {
    video: h264::Video,
    scratch: Scratch,
    streams: [Streams; 2],
    zstd: stream::ZstdFrame,
}

impl Default for Codecs {
    fn default() -> Self {
        Self {
            zstd: stream::ZstdFrame::default(),
            video: h264::Video::default(),
            scratch: Scratch::default(),
            streams: [Compression::Zlib, Compression::Zstd].map(|codec| Streams {
                tight: std::array::from_fn(|_| stream::Inflater::New(codec)),
                zrle: stream::Inflater::New(codec),
            }),
        }
    }
}

impl Codecs {
    pub(super) fn unpack<'a>(
        &mut self,
        buffer: &'a mut Buffer,
        src: &'a [u8],
        limit: usize,
    ) -> RfbResult<&'a [u8]> {
        if src.first() == Some(&0) {
            return Ok(src);
        }
        let size = zstd_safe::get_frame_content_size(src)
            .ok()
            .flatten()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(VncError::InvalidImageData)?;
        if size > limit {
            return Err(VncError::DecodedSize {
                length: size,
                limit,
            });
        }
        let output = buffer.writable(size)?;
        self.zstd.decompress(src, output)?;
        Ok(output)
    }

    pub(super) async fn datagram(
        &mut self,
        frame: &mut Framebuffer,
        mut data: &[u8],
        path: Path<'_>,
    ) -> RfbResult<()> {
        if data.len() < 4 || data.get_u16() != 0 {
            return Err(VncError::InvalidImageData);
        }
        let count = data.get_u16();
        if count == 0 {
            return Err(VncError::InvalidImageData);
        }
        self.update(frame, &mut data, count, path).await?;
        if !data.is_empty() {
            return Err(VncError::InvalidImageData);
        }
        Ok(())
    }

    pub(super) async fn update(
        &mut self,
        frame: &mut Framebuffer,
        input: &mut impl PayloadRead,
        count: u16,
        path: Path<'_>,
    ) -> RfbResult<()> {
        let mut request = FrameRequest::Incremental(frame.size);
        let mut schedule = match path {
            Path::Ordered(send) => Some(send),
            _ => None,
        };
        for index in 0..count {
            let header = path.read(frame, input, index, count).await;
            let rect = header.inspect_err(|error| {
                let screen = frame.size.dimensions();
                tracing::warn!(index, count, ?screen, %error, "RFB rectangle header");
            })?;
            let image = match rect {
                Rectangle::LastRect => break,
                Rectangle::DesktopSize(size) => {
                    *frame = Framebuffer::new(size);
                    self.video.reset();
                    request = FrameRequest::Full(size);
                    continue;
                }
                Rectangle::Copy { source, target } => {
                    frame.copy(source, target)?;
                    continue;
                }
                Rectangle::Image(image) => image,
                Rectangle::Empty | Rectangle::Page(_) => continue,
            };
            if index + 1 == count
                && !matches!(image, Image::Overlay(..))
                && let Some(send) = schedule.take()
            {
                send(request);
            }
            if let Err(error) = self.decode(frame, image, input).await {
                let batch = frame.batch;
                tracing::warn!(index, count, ?batch, ?image, %error, "RFB image");
                return Err(error);
            }
        }
        if let Some(send) = schedule {
            send(request);
        }
        Ok(())
    }

    async fn planar(
        &mut self,
        target: crate::frame::Raster<'_>,
        reader: &mut impl PayloadRead,
    ) -> RfbResult<()> {
        let length = reader.read_u32().await? as usize;
        let data = reader.payload(length, &mut self.scratch.payload).await?;
        let planes = self.scratch.filtered.writable(target.size.area() * 3)?;
        self.zstd.planar(data, planes, target)
    }

    async fn decode(
        &mut self,
        frame: &mut Framebuffer,
        image: Image,
        reader: &mut impl PayloadRead,
    ) -> RfbResult<()> {
        let scratch = &mut self.scratch;
        match image {
            Image::ResetVideo => {
                self.video.reset();
                Ok(())
            }
            Image::Planar(rect) => self.planar(frame.raster(rect)?, reader).await,
            Image::Overlay(rect, generation) => {
                let target = frame.overlay(rect, generation)?;
                self.planar(target, reader).await
            }
            Image::Raw(rect) => {
                let target = frame.raster(rect)?;
                let bytes = bytemuck::cast_slice_mut(target.pixels);
                reader.read_exact(bytes).await?;
                Ok(())
            }
            Image::Video(packet) => {
                let data = reader.payload(packet.length, &mut scratch.payload).await?;
                self.video.picture(frame, packet, data)
            }
            Image::Tight(rect, compression) => {
                let streams = &mut self.streams[compression as usize].tight;
                let mut decoder = tight::Decoder { streams, scratch };
                decoder.decode(reader, frame, rect).await
            }
            Image::Zrle(rect, compression) => {
                let stream = &mut self.streams[compression as usize].zrle;
                let length = reader.read_u32().await? as usize;
                let data = reader.payload(length, &mut scratch.payload).await?;
                let target = frame.raster(rect)?;
                let block = stream.reader(data)?;
                zrle::TileReader::decode(block, target, &mut scratch.filtered)
            }
        }
    }
}
