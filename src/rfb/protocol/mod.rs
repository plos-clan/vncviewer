mod encoding;
mod messages;
mod picture;

use super::memory::BUFFER_BYTES;
use super::{RfbResult, VncError};
use crate::frame::{ImageSize, Pixel};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

pub(crate) use encoding::{Compression, Image, Page, Rectangle, VideoPacket, VideoReset};
pub(crate) use messages::{Fence, FrameRequest, ServerMsg, UpdateCommand};
pub(crate) use picture::PictureMode;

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
    if size.area() > BUFFER_BYTES / size_of::<Pixel>() {
        return Err(VncError::ResourceLimit);
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Rect;

    #[test]
    fn screen_limits_and_rectangle_edges_are_checked_separately() {
        let empty = image_size(0, 1);
        let oversized = image_size(u16::MAX, u16::MAX);
        assert!(matches!(empty, Err(VncError::InvalidImageData)));
        assert!(matches!(oversized, Err(VncError::ResourceLimit)));

        let screen = image_size(u16::MAX, 2).unwrap();
        let pixel = image_size(1, 1).unwrap();
        let last = [u16::MAX - 1, 1];
        assert!(Rect::within(last, pixel, screen).is_some());
        assert!(Rect::within([u16::MAX, 1], pixel, screen).is_none());
        assert!(Rect::within([0, 2], pixel, screen).is_none());
    }
}
