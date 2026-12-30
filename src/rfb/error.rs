use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum VncError {
    #[error("Unsupported security type {0}")]
    SecurityType(u32),
    #[error("Auth is required but no password provided")]
    MissingPassword,
    #[error("Auth is required but no username provided")]
    MissingUsername,
    #[error("Unknown server message")]
    WrongServerMessage,
    #[error("Image data cannot be decoded correctly")]
    InvalidImageData,
    #[error("Invalid Tight JPEG: {0}")]
    Jpeg(#[from] zune_jpeg::errors::DecodeErrors),
    #[error("H.264 decoding failed: {0}")]
    Video(#[from] openh264::Error),
    #[error("Invalid H.264 header: {0:?}")]
    VideoHeader(h264_reader::rbsp::BitReaderError),
    #[error("VNC message exceeds the memory budget")]
    ResourceLimit,
    #[error("VNC input exceeds the memory budget")]
    InputOverflow,
    #[error("VNC buffer allocation failed: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[error("VNC Error with message: {0}")]
    General(String),
}

impl From<h264_reader::rbsp::BitReaderError> for VncError {
    fn from(error: h264_reader::rbsp::BitReaderError) -> Self {
        Self::VideoHeader(error)
    }
}
