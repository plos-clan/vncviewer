use bytes::BufMut;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::encoding::{CONTINUOUS_UPDATES, COPY_RECT, DESKTOP_SIZE, FENCE, LAST_RECT};
use super::encoding::{H264, PAGE, PLANAR, RAW, TIGHT, TIGHT_ZSTD, ZRLE, ZSTD_RLE};
use super::{FrameRequest, UpdateCommand};
use crate::frame::ImageSize;
use crate::rfb::RfbResult;
use crate::rfb::memory::{METADATA_BYTES, TextRead};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum PictureMode {
    #[default]
    Balanced,
    LowBandwidth,
    Lossless,
}

impl PictureMode {
    const ENCODINGS: [i32; 13] = [
        i32::from_be_bytes(*b"VDG5"),
        PAGE,
        PLANAR,
        COPY_RECT,
        TIGHT_ZSTD,
        ZSTD_RLE,
        TIGHT,
        ZRLE,
        RAW,
        DESKTOP_SIZE,
        LAST_RECT,
        FENCE,
        CONTINUOUS_UPDATES,
    ];
    const QUALITY: i32 = -32;
    const COMPRESSION: i32 = -256;
    const INIT_BYTES: usize = 24 + 4 * (Self::ENCODINGS.len() + 3) + UpdateCommand::BYTES;

    pub(in crate::rfb) async fn initialize(
        self,
        stream: &mut (impl TextRead + AsyncWrite),
    ) -> RfbResult<ImageSize> {
        stream.write_u8(1).await?;
        stream.flush().await?;
        let screen = Self::server_init(stream).await?;
        let request = UpdateCommand::Request(FrameRequest::Full(screen)).packet();
        let hints: &[i32] = match self {
            Self::Balanced => &[H264, Self::COMPRESSION + 2, Self::QUALITY + 6],
            Self::LowBandwidth => &[H264, Self::COMPRESSION + 6, Self::QUALITY + 3],
            Self::Lossless => &[Self::COMPRESSION + 6],
        };
        let mut packet = [0; Self::INIT_BYTES];
        let mut output = &mut packet[..];
        output.put_u32(0);
        output.put_slice(&[32, 24, 0, 1]);
        output.put_slice(&[0, 255, 0, 255, 0, 255]);
        output.put_slice(&[0, 8, 16, 0, 0, 0]);
        output.put_slice(&[2, 0]);
        output.put_u16((Self::ENCODINGS.len() + hints.len()) as u16);
        for &id in Self::ENCODINGS.iter().chain(hints) {
            output.put_i32(id);
        }
        output.put_slice(&request);
        let len = Self::INIT_BYTES - output.len();
        stream.write_all(&packet[..len]).await?;
        stream.flush().await?;
        Ok(screen)
    }

    async fn server_init(stream: &mut impl TextRead) -> RfbResult<ImageSize> {
        let width = stream.read_u16().await?;
        let height = stream.read_u16().await?;
        let screen = super::image_size(width, height)?;
        stream.read_exact(&mut [0; 16]).await?;
        let name = stream.read_text(METADATA_BYTES).await?;
        tracing::info!("VNC connected: {name}");
        Ok(screen)
    }
}
