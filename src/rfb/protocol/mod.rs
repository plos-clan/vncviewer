mod encoding;
mod messages;
mod picture;
mod rect;

pub(crate) use encoding::{Compression, Image, Page, Rectangle, VideoPacket, VideoReset};
pub(crate) use messages::{Fence, FrameRequest, ServerMsg, UpdateCommand};
pub(crate) use picture::PictureMode;

pub(super) trait PacketSink {
    async fn send(&self, packet: &[u8]) -> std::io::Result<()>;
}
