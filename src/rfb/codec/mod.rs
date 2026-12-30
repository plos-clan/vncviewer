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
pub(super) use stream::Envelope;
use tokio::io::AsyncReadExt;

pub(super) enum Path<'a> {
    Ordered(&'a (dyn Fn(FrameRequest) + Sync)),
    Media,
    Preview,
    Replay,
}

impl Path<'_> {
    fn batch(&self, first: &Rectangle, count: u16) -> RfbResult<Batch> {
        use Rectangle::{Copy, Page};
        match (self, first) {
            (Self::Replay, Copy { .. }) => Ok(Batch::Direct),
            (Self::Ordered(_) | Self::Media, Page(p)) if count > 1 => Ok(Batch::Page(*p)),
            (Self::Replay, _) | (_, Page(_)) => Err(VncError::InvalidImageData),
            (Self::Preview, _) => Ok(Batch::Preview),
            _ => Ok(Batch::Direct),
        }
    }

    fn accepts(&self, image: &Image, direct: bool) -> bool {
        match image {
            Image::Zrle(..) => matches!(self, Self::Ordered(_)),
            Image::ResetVideo => direct && matches!(self, Self::Ordered(_)),
            Image::Video(_) => direct && !matches!(self, Self::Replay),
            _ => true,
        }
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
        let ordered = matches!(path, Path::Ordered(_));
        let mut direct = false;
        let mut request = FrameRequest::Incremental(frame.size);
        let mut tail = None;
        for index in 0..count {
            let rect = Rectangle::read(input, frame.size).await?;
            if let Rectangle::Overlay { rect, generation } = rect
                && count == 1
                && !matches!(path, Path::Replay)
            {
                let target = frame.overlay(rect, generation)?;
                self.planar(target, input).await?;
                break;
            }
            if index == 0 {
                let batch = path.batch(&rect, count)?;
                direct = matches!(batch, Batch::Direct);
                frame.begin(batch, count)?;
            }
            if let Rectangle::DesktopSize(size) = rect
                && ordered
                && direct
            {
                *frame = Framebuffer::new(size);
                self.video.reset();
                request = FrameRequest::Full(size);
                continue;
            }
            if let Rectangle::Copy { source, target } = rect
                && direct
            {
                frame.copy(source, target);
                continue;
            }
            let image = match rect {
                Rectangle::Page(_) if index == 0 => continue,
                Rectangle::LastRect if ordered && direct => break,
                Rectangle::Empty if ordered && direct => continue,
                Rectangle::Image(image) if path.accepts(&image, direct) => image,
                _ => return Err(VncError::InvalidImageData),
            };
            if ordered && index + 1 == count {
                tail = Some(image);
                break;
            }
            self.decode(frame, image, input).await?;
        }
        if let Path::Ordered(schedule) = path {
            schedule(request);
        }
        if let Some(image) = tail {
            self.decode(frame, image, input).await?;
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
