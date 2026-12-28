use super::image_size;
use crate::frame::{ImageSize, Rect};
use crate::rfb::{RfbResult, VncError};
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

#[derive(Clone, Copy)]
pub(crate) enum Compression {
    Zlib,
    Zstd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoReset {
    None,
    Region,
    All,
}

pub(crate) struct VideoPacket {
    pub rect: Rect,
    pub length: usize,
    pub reset: VideoReset,
}

pub(crate) enum Image {
    ResetVideo,
    Planar(Rect),
    Raw(Rect),
    Tight(Rect, Compression),
    Zrle(Rect, Compression),
    Video(VideoPacket),
}

#[derive(Clone, Copy)]
pub(crate) struct Page {
    pub generation: u32,
    pub part: u32,
    pub last: bool,
    pub revisable: bool,
}

pub(crate) enum Rectangle {
    Page(Page),
    Overlay { rect: Rect, generation: u32 },
    Image(Image),
    Copy { source: Rect, target: Rect },
    DesktopSize(ImageSize),
    Empty,
    LastRect,
}

impl Rectangle {
    pub(in crate::rfb) async fn read(
        input: &mut (impl AsyncRead + Unpin),
        screen: ImageSize,
    ) -> RfbResult<Self> {
        let mut fields = [[0; 2]; 4];
        input.read_exact(fields.as_flattened_mut()).await?;
        let [x, y, width, height] = fields.map(u16::from_be_bytes);
        let encoding = input.read_i32().await?;
        let region = || {
            let size = image_size(width, height)?;
            Rect::within([x, y], size, screen).ok_or(VncError::InvalidImageData)
        };
        if encoding == H264 {
            let length = input.read_u32().await? as usize;
            let reset = match input.read_u32().await? & 3 {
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
        let image = match encoding {
            PAGE if fields == [[0; 2]; 4] => {
                let generation = input.read_u32().await?;
                let part = input.read_u32().await?;
                let flags = input.read_u8().await?;
                if flags > 3 {
                    return Err(VncError::InvalidImageData);
                }
                let page = Page {
                    generation,
                    part,
                    last: flags & 1 != 0,
                    revisable: flags & 2 != 0,
                };
                return Ok(Self::Page(page));
            }
            PAGE => {
                let rect = region()?;
                let generation = input.read_u32().await?;
                return Ok(Self::Overlay { rect, generation });
            }
            LAST_RECT => return Ok(Self::LastRect),
            DESKTOP_SIZE => return image_size(width, height).map(Self::DesktopSize),
            COPY_RECT => {
                let target = region()?;
                let origin = [input.read_u16().await?, input.read_u16().await?];
                let Some(source) = Rect::within(origin, target.size, screen) else {
                    return Err(VncError::InvalidImageData);
                };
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
