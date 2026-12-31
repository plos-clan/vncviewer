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
    #[error("VNC image {width}×{height} exceeds {limit} pixels")]
    ImageSize {
        width: u16,
        height: u16,
        limit: usize,
    },
    #[error("H.264 picture needs {blocks} macroblocks, limit {limit}")]
    VideoSize { blocks: u64, limit: u64 },
    #[error("Cannot allocate a VNC frame of {0} pixels")]
    FrameAllocation(usize),
    #[error("VNC update needs {pending} rectangles, limit {limit}")]
    Rectangles { pending: usize, limit: usize },
    #[error("VNC scratch needs {requested} pixels, limit {limit}")]
    Staging { requested: usize, limit: usize },
    #[error("VNC update covers {pixels} pixels including rewrites, limit {limit}")]
    UpdateWork { pixels: usize, limit: usize },
    #[error("VNC payload needs {length} bytes, limit {limit}")]
    Payload { length: usize, limit: usize },
    #[error("Cannot allocate space for {0} VNC fragments")]
    Fragments(usize),
    #[error("VNC fragments use {used} bytes, need {payload} more, {room} available")]
    Assembly {
        used: usize,
        payload: usize,
        room: usize,
    },
    #[error("VNC update {actual} cannot follow decoded update {decoded}")]
    MissingReference { decoded: u64, actual: u64 },
    #[error("VNC replay needs {length} bytes, {remaining} left")]
    ReplaySize { length: usize, remaining: usize },
    #[error("Decoded VNC data needs {length} bytes, limit {limit}")]
    DecodedSize { length: usize, limit: usize },
    #[error("Unexpected VNC page {generation}, part {part}")]
    PageOrder { generation: u32, part: u32 },
    #[error("VNC text needs {length} bytes, limit {maximum}")]
    TextSize { length: usize, maximum: usize },
    #[error("VNC fence has {0} bytes, limit 64")]
    FenceSize(usize),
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

impl VncError {
    pub(super) fn recoverable(&self) -> bool {
        use VncError::*;
        match self {
            IoError(error) => error.kind() != std::io::ErrorKind::OutOfMemory,
            InvalidImageData | MissingReference { .. } | PageOrder { .. } => true,
            Jpeg(_) | Video(_) | VideoHeader(_) => true,
            _ => false,
        }
    }
}
