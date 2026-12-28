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
    fn accepts(&self, image: &Image, still: bool) -> bool {
        match image {
            Image::Zrle(..) => matches!(self, Self::Ordered(_)),
            Image::ResetVideo => !still && matches!(self, Self::Ordered(_)),
            Image::Video(_) => !still && !matches!(self, Self::Replay),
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
        let preview = matches!(path, Path::Preview);
        let mut still = preview;
        let mut request = FrameRequest::Incremental(frame.size);
        let mut tail = None;
        for index in 0..count {
            let rect = Rectangle::read(input, frame.size).await?;
            let replay_start = index == 0 && matches!(path, Path::Replay);
            if replay_start && !matches!(rect, Rectangle::Copy { .. }) {
                return Err(VncError::InvalidImageData);
            }
            if let Rectangle::Overlay { rect, generation } = rect {
                if count != 1 {
                    return Err(VncError::InvalidImageData);
                }
                let target = frame.overlay(rect, generation)?;
                self.planar(target, input).await?;
                break;
            }
            if let Rectangle::Page(page) = rect {
                let paged = ordered || matches!(path, Path::Media);
                if !paged || index != 0 || count < 2 {
                    return Err(VncError::InvalidImageData);
                }
                frame.begin(Batch::Page(page), count)?;
                still = true;
                continue;
            }
            if index == 0 {
                let batch = if preview {
                    Batch::Preview
                } else {
                    Batch::Direct
                };
                frame.begin(batch, count)?;
            }
            let image = match rect {
                Rectangle::LastRect if ordered && !still => break,
                Rectangle::Empty if ordered && !still => continue,
                Rectangle::DesktopSize(size) if ordered && !still => {
                    *frame = Framebuffer::new(size);
                    self.video.reset();
                    request = FrameRequest::Full(size);
                    continue;
                }
                Rectangle::Copy { source, target } if !still => {
                    frame.copy(source, target);
                    continue;
                }
                Rectangle::Image(image) if path.accepts(&image, still) => image,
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
        target: super::framebuffer::Raster<'_>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{ImageSize, Pixel, Rect};

    #[tokio::test]
    async fn replay_applies_copies_in_order_before_publication() {
        let size = ImageSize::new(3, 1).unwrap();
        let mut frame = Framebuffer::new(size);
        let mut codecs = Codecs::default();
        let seed = frame.raster(Rect::from(size)).unwrap();
        seed.pixels[0] = Pixel([19, 30, 42, 255]);
        let original = frame.finish().unwrap().unwrap().pixels;
        for x in [1u8, 2] {
            let mut packet = vec![0, 0, 0, 1];
            let coordinates = [0, x, 0, 0, 0, 1, 0, 1];
            let copy = [0, 0, 0, 1, 0, x - 1, 0, 0];
            packet.extend(coordinates);
            packet.extend(copy);
            codecs
                .datagram(&mut frame, &packet, Path::Replay)
                .await
                .unwrap();
        }
        let published = frame.finish().unwrap().unwrap();
        assert!(published.pixels.iter().all(|p| p.0 == original[0].0));
        assert_ne!(original[1].0, original[0].0);
    }
}
