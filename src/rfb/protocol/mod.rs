mod encoding;
mod messages;
mod picture;

use super::memory::BUFFER_BYTES;
use super::{RfbResult, VncError};
use crate::frame::{ImageSize, Pixel};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

pub(super) use encoding::{Compression, Image, Page, Rectangle, VideoPacket, VideoReset};
pub(super) use messages::{Fence, FrameRequest, ServerMsg, UpdateCommand};
pub(crate) use picture::PictureMode;

pub(super) const MTU: usize = 1200;
pub(super) const BODY: usize = MTU - 32;
pub(super) const STATUS_BYTES: usize = 28;
pub(super) const REPORT_BYTES: usize = 8 + 8 + 4;
pub(super) const INPUT_BYTES: usize = BODY - STATUS_BYTES - REPORT_BYTES;
pub(super) type InputPacket = [u8; INPUT_BYTES];
pub(super) const HISTORY_HEADER: usize = 8 + 8 + 2 + 2;
pub(super) const EDGE_LIMIT: usize = (INPUT_BYTES - HISTORY_HEADER) / 8;

pub(super) trait PacketSink {
    async fn send(&self, packet: &[u8]) -> std::io::Result<()>;
}

impl<W: AsyncWrite + Unpin> PacketSink for Mutex<W> {
    async fn send(&self, packet: &[u8]) -> std::io::Result<()> {
        let mut writer = self.lock().await;
        writer.write_all(packet).await?;
        writer.flush().await
    }
}

fn image_size(width: u16, height: u16) -> RfbResult<ImageSize> {
    let size = ImageSize::new(width, height).ok_or(VncError::InvalidImageData)?;
    let limit = BUFFER_BYTES / size_of::<Pixel>();
    if size.area() > limit {
        return Err(VncError::ImageSize {
            width,
            height,
            limit,
        });
    }
    Ok(size)
}
