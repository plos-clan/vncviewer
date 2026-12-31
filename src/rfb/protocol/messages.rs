use crate::frame::ImageSize;
use crate::rfb::memory::{TEXT_BYTES, TextRead};
use crate::rfb::{RfbResult as Result, VncError};
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Clone, Copy)]
pub(in crate::rfb) enum FrameRequest {
    Full(ImageSize),
    Incremental(ImageSize),
}

pub(in crate::rfb) enum UpdateCommand {
    Request(FrameRequest),
    Subscribe(ImageSize),
    Pause,
    Receipt { sequence: u64, loss: u8 },
}

impl UpdateCommand {
    pub(in crate::rfb) const BYTES: usize = 10;

    pub(in crate::rfb) fn packet(self) -> [u8; Self::BYTES] {
        let mut packet = [0; Self::BYTES];
        let (kind, flag, size) = match self {
            Self::Request(FrameRequest::Full(size)) => (3, 0, size),
            Self::Request(FrameRequest::Incremental(size)) => (3, 1, size),
            Self::Subscribe(size) => (150, 1, size),
            Self::Pause => {
                packet[0] = 150;
                return packet;
            }
            Self::Receipt { sequence, loss } => {
                packet[..2].copy_from_slice(&[252, loss]);
                packet[2..].copy_from_slice(&sequence.to_be_bytes());
                return packet;
            }
        };
        packet[..2].copy_from_slice(&[kind, flag]);
        let [width, height] = size.dimensions();
        packet[6..8].copy_from_slice(&(width as u16).to_be_bytes());
        packet[8..].copy_from_slice(&(height as u16).to_be_bytes());
        packet
    }
}

#[derive(Debug)]
pub(in crate::rfb) struct Fence {
    packet: [u8; 73],
}

impl Fence {
    async fn read(reader: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let mut packet = [0; 73];
        packet[0] = 248;
        reader.read_exact(&mut packet[1..9]).await?;
        let length = usize::from(packet[8]);
        let payload = packet
            .get_mut(9..9 + length)
            .ok_or(VncError::FenceSize(length))?;
        reader.read_exact(payload).await?;
        Ok(Self { packet })
    }

    pub(in crate::rfb) fn reply(&mut self) -> Option<(&[u8], Option<u64>)> {
        let flags = u32::from_be_bytes(self.packet[4..8].try_into().unwrap());
        if flags & (1 << 31) == 0 {
            return None;
        }
        self.packet[4..8].copy_from_slice(&(flags & 3).to_be_bytes());
        let length = usize::from(self.packet[8]);
        let response = &self.packet[..9 + length];
        let end = response[9..].try_into().ok().map(u64::from_be_bytes);
        Some((response, end))
    }
}

#[derive(Debug)]
pub(in crate::rfb) enum ServerMsg {
    FramebufferUpdate(u16),
    Datagram([u8; 32]),
    Replay { epoch: u64, first: u64, count: u16 },
    EndOfContinuousUpdates,
    Fence(Fence),
    Bell,
    ServerCutText(String),
}

impl ServerMsg {
    pub(in crate::rfb) async fn read(tag: u8, input: &mut impl TextRead) -> Result<Self> {
        match tag {
            0 => {
                input.read_u8().await?;
                Ok(Self::FramebufferUpdate(input.read_u16().await?))
            }
            2 => Ok(Self::Bell),
            3 => {
                input.read_exact(&mut [0; 3]).await?;
                input.read_text(TEXT_BYTES).await.map(Self::ServerCutText)
            }
            250 => {
                let mut offer = [0; 32];
                input.read_exact(&mut offer).await?;
                Ok(Self::Datagram(offer))
            }
            251 => Ok(Self::Replay {
                epoch: input.read_u64().await?,
                first: input.read_u64().await?,
                count: input.read_u16().await?,
            }),
            150 => Ok(Self::EndOfContinuousUpdates),
            248 => Fence::read(input).await.map(Self::Fence),
            _ => Err(VncError::WrongServerMessage),
        }
    }
}
