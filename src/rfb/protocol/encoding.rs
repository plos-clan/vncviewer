use super::image_size;
use crate::frame::{ImageSize, Rect};
use crate::rfb::{RfbResult, VncError};
use bytes::Buf;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) const COPY_RECT: i32 = 1;
pub(super) const H264: i32 = 50;
pub(super) const FENCE: i32 = -312;
pub(super) const CONTINUOUS_UPDATES: i32 = -313;
pub(super) const DESKTOP_SIZE: i32 = -223;
pub(super) const LAST_RECT: i32 = -224;

pub(super) const PLANAR: i32 = i32::from_be_bytes(*b"VPD1");
pub(super) const PAGE: i32 = i32::from_be_bytes(*b"VPG2");
pub(super) const RAW: i32 = 0;
pub(super) const TIGHT: i32 = 7;
pub(super) const ZRLE: i32 = 16;
pub(super) const TIGHT_ZSTD: i32 = 26;
pub(super) const ZSTD_RLE: i32 = 28;

#[derive(Debug, Clone, Copy)]
pub(in crate::rfb) enum Compression {
    Zlib,
    Zstd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::rfb) enum VideoReset {
    None,
    Region,
    All,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::rfb) struct VideoPacket {
    pub(in crate::rfb) rect: Rect,
    pub(in crate::rfb) length: usize,
    pub(in crate::rfb) reset: VideoReset,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::rfb) enum Image {
    ResetVideo,
    Planar(Rect),
    Overlay(Rect, u32),
    Raw(Rect),
    Tight(Rect, Compression),
    Zrle(Rect, Compression),
    Video(VideoPacket),
}

#[derive(Debug, Clone, Copy)]
pub(in crate::rfb) struct Page {
    pub(in crate::rfb) generation: u32,
    pub(in crate::rfb) part: u32,
    pub(in crate::rfb) last: bool,
    pub(in crate::rfb) revisable: bool,
}

impl Page {
    async fn read(input: &mut (impl AsyncRead + Unpin)) -> RfbResult<Self> {
        let mut fields = [0; 9];
        input.read_exact(&mut fields).await?;
        let mut fields = fields.as_slice();
        let generation = fields.get_u32();
        let part = fields.get_u32();
        let flags = fields.get_u8();
        if flags > 3 {
            return Err(VncError::InvalidImageData);
        }
        Ok(Self {
            generation,
            part,
            last: flags & 1 != 0,
            revisable: flags & 2 != 0,
        })
    }

    pub(in crate::rfb) fn follows(self, previous: Self) -> bool {
        !previous.last
            && self.generation == previous.generation
            && self.revisable == previous.revisable
            && previous.part.checked_add(1) == Some(self.part)
    }
}

#[derive(Debug, Clone, Copy)]
pub(in crate::rfb) enum Rectangle {
    Page(Page),
    Image(Image),
    Copy { source: Rect, target: Rect },
    DesktopSize(ImageSize),
    Empty,
    LastRect,
}

impl Rectangle {
    pub(in crate::rfb) const HEADER_BYTES: usize = 12;

    pub(in crate::rfb) async fn read(
        input: &mut (impl AsyncRead + Unpin),
        screen: ImageSize,
    ) -> RfbResult<Self> {
        let mut header = [0; Self::HEADER_BYTES];
        input.read_exact(&mut header).await?;
        let mut fields = header.as_slice();
        let origin = [fields.get_u16(), fields.get_u16()];
        let width = fields.get_u16();
        let height = fields.get_u16();
        let encoding = fields.get_i32();
        let region = || {
            let size = image_size(width, height)?;
            screen
                .region(origin, size)
                .ok_or(VncError::InvalidImageData)
        };
        if encoding == H264 {
            let info = input.read_u64().await?;
            let length = (info >> 32) as usize;
            let reset = match info & 3 {
                0 => VideoReset::None,
                1 => VideoReset::Region,
                _ => VideoReset::All,
            };
            match (length, reset) {
                (0, VideoReset::All) => return Ok(Self::Image(Image::ResetVideo)),
                (0, VideoReset::None) => return Ok(Self::Empty),
                (0, _) if width == 0 || height == 0 => return Ok(Self::Empty),
                _ => {}
            }
            let rect = region()?;
            let packet = VideoPacket {
                rect,
                length,
                reset,
            };
            return Ok(Self::Image(Image::Video(packet)));
        }
        if encoding == PAGE && header[..8] == [0; 8] {
            return Page::read(input).await.map(Self::Page);
        }
        let image = match encoding {
            PAGE => {
                let rect = region()?;
                let generation = input.read_u32().await?;
                Image::Overlay(rect, generation)
            }
            LAST_RECT => return Ok(Self::LastRect),
            DESKTOP_SIZE => return image_size(width, height).map(Self::DesktopSize),
            COPY_RECT => {
                let target = region()?;
                let position = input.read_u32().await?;
                let origin = [(position >> 16) as u16, position as u16];
                let source = screen.region(origin, target.size);
                let source = source.ok_or(VncError::InvalidImageData)?;
                return Ok(Self::Copy { source, target });
            }
            PLANAR => Image::Planar(region()?),
            RAW => Image::Raw(region()?),
            TIGHT => Image::Tight(region()?, Compression::Zlib),
            TIGHT_ZSTD => Image::Tight(region()?, Compression::Zstd),
            ZRLE => Image::Zrle(region()?, Compression::Zlib),
            ZSTD_RLE => Image::Zrle(region()?, Compression::Zstd),
            _ => return Err(VncError::WrongServerMessage),
        };
        Ok(Self::Image(image))
    }
}
