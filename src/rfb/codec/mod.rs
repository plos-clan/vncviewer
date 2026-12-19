mod color;
mod h264;
mod stream;
mod tight;
mod zrle;

use super::VncError;
use super::framebuffer::Framebuffer;
use super::memory::{Buffer, PayloadRead};
use super::protocol::{Compression, FrameRequest, Image, Rectangle};
use crate::frame::ImageSize;
use bytes::Buf;
use tokio::io::AsyncReadExt;

pub(super) enum Path<'a> {
    Ordered(&'a (dyn Fn(FrameRequest) + Sync)),
    Media,
    Preview,
}

impl Path<'_> {
    fn accepts(&self, image: &Image, still: bool) -> bool {
        match image {
            Image::Zrle(..) => matches!(self, Self::Ordered(_)),
            Image::ResetVideo => !still && matches!(self, Self::Ordered(_)),
            Image::Video(_) => !still,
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

pub(super) struct Desktop {
    pub frame: Framebuffer,
    video: h264::Video,
    scratch: Scratch,
    streams: [Streams; 2],
    planar: stream::Planar,
}

impl Desktop {
    pub(super) fn new(size: ImageSize) -> Self {
        Self {
            frame: Framebuffer::new(size),
            planar: stream::Planar::default(),
            video: h264::Video::default(),
            scratch: Scratch::default(),
            streams: [Compression::Zlib, Compression::Zstd].map(|codec| Streams {
                tight: std::array::from_fn(|_| stream::Inflater::New(codec)),
                zrle: stream::Inflater::New(codec),
            }),
        }
    }

    pub(super) async fn datagram(
        &mut self,
        mut data: &[u8],
        preview: bool,
    ) -> Result<(), VncError> {
        if data.len() < 4 || data.get_u16() != 0 {
            return Err(VncError::InvalidImageData);
        }
        let count = data.get_u16();
        let path = if preview { Path::Preview } else { Path::Media };
        self.update(&mut data, count, path).await?;
        if !data.is_empty() {
            return Err(VncError::InvalidImageData);
        }
        Ok(())
    }

    pub(super) async fn update(
        &mut self,
        input: &mut impl PayloadRead,
        count: u16,
        path: Path<'_>,
    ) -> Result<(), VncError> {
        let ordered = matches!(path, Path::Ordered(_));
        let preview = matches!(path, Path::Preview);
        let mut page = None;
        let mut request = FrameRequest::Incremental(self.frame.size);
        let mut tail = None;
        for index in 0..count {
            let rect = Rectangle::read(input, self.frame.size).await?;
            if index == 0 {
                page = match rect {
                    Rectangle::Page(p) if !preview && count > 1 => Some(p),
                    Rectangle::Page(_) => return Err(VncError::InvalidImageData),
                    _ => None,
                };
                self.frame.begin(page, count)?;
                if page.is_some() {
                    continue;
                }
            }
            let still = page.is_some() || preview;
            let image = match rect {
                Rectangle::LastRect if ordered && !still => break,
                Rectangle::Empty if ordered && !still => continue,
                Rectangle::DesktopSize(size) if ordered && !still => {
                    request = self.resize(size);
                    continue;
                }
                Rectangle::Copy { source, target } if !still => {
                    self.frame.copy(source, target);
                    continue;
                }
                Rectangle::Image(image) if path.accepts(&image, still) => image,
                _ => return Err(VncError::InvalidImageData),
            };
            if ordered && index + 1 == count {
                tail = Some(image);
                break;
            }
            self.decode(image, input).await?;
        }
        if let Path::Ordered(schedule) = path {
            schedule(request);
        }
        if let Some(image) = tail {
            self.decode(image, input).await?;
        }
        Ok(())
    }

    fn resize(&mut self, size: ImageSize) -> FrameRequest {
        self.frame = Framebuffer::new(size);
        self.video.reset();
        FrameRequest::Full(size)
    }

    async fn decode(
        &mut self,
        image: Image,
        reader: &mut impl PayloadRead,
    ) -> Result<(), VncError> {
        let frame = &mut self.frame;
        let scratch = &mut self.scratch;
        match image {
            Image::ResetVideo => {
                self.video.reset();
                Ok(())
            }
            Image::Planar(rect) => {
                let length = reader.read_u32().await? as usize;
                let data = reader.payload(length, &mut scratch.payload).await?;
                let target = frame.raster(rect)?;
                let planes = scratch.filtered.writable(rect.size.area() * 3)?;
                self.planar.decode(data, planes, target)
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
                stream.decode_zrle(data, frame.raster(rect)?, &mut scratch.filtered)
            }
        }
    }
}
