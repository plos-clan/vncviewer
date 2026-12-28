use crate::frame::ImageSize;
use crate::rfb::events::{InputEvent, KeyStroke};
use crate::rfb::memory::{TEXT_BYTES, TextRead};
use crate::rfb::{RfbResult, VncError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Clone, Copy)]
pub(crate) enum FrameRequest {
    Full(ImageSize),
    Incremental(ImageSize),
}

pub(crate) enum UpdateCommand {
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

impl KeyStroke {
    pub(in crate::rfb) fn encode(self, packet: &mut [u8; 16]) -> &[u8] {
        let (symbol, range) = match self {
            Self::Down(key) => (key, 0..8),
            Self::Up(key) => (key, 8..16),
            Self::Tap(key) | Self::Repeat(key) => (key, 0..16),
        };
        let (down, up) = packet.split_at_mut(8);
        down[0] = 4;
        down[1] = 1;
        down[4..].copy_from_slice(&symbol.raw().to_be_bytes());
        up.copy_from_slice(down);
        up[1] = 0;
        &packet[range]
    }
}

impl crate::rfb::Pointer {
    pub(in crate::rfb) fn packet(self) -> [u8; 8] {
        let mut payload = [5, self.buttons, 0, 0, 0, 0, 0, 0];
        payload[2..4].copy_from_slice(&self.x.to_be_bytes());
        payload[4..6].copy_from_slice(&self.y.to_be_bytes());
        payload
    }
}

impl InputEvent {
    pub(in crate::rfb) async fn write(
        self,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> RfbResult<()> {
        match self {
            Self::Key(stroke) => writer.write_all(stroke.encode(&mut [0; 16])).await?,
            Self::Motion {
                point,
                serial: Some(id),
            } => {
                let mut packet = [0; 13];
                packet[0] = 251;
                packet[1..9].copy_from_slice(&id.to_be_bytes());
                packet[9..11].copy_from_slice(&point.x.to_be_bytes());
                packet[11..].copy_from_slice(&point.y.to_be_bytes());
                writer.write_all(&packet).await?;
            }
            Self::Motion {
                point,
                serial: None,
            }
            | Self::Buttons(point) => {
                writer.write_all(&point.packet()[..6]).await?;
            }
            Self::Clipboard(text) => {
                let mut header = [6, 0, 0, 0, 0, 0, 0, 0];
                let Ok(length) = u32::try_from(text.len()) else {
                    return Err(VncError::ResourceLimit);
                };
                header[4..].copy_from_slice(&length.to_be_bytes());
                writer.write_all(&header).await?;
                writer.write_all(text.as_bytes()).await?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Fence {
    packet: [u8; 73],
}

impl Fence {
    async fn read(reader: &mut (impl AsyncRead + Unpin)) -> RfbResult<Self> {
        let mut packet = [0; 73];
        packet[0] = 248;
        reader.read_exact(&mut packet[1..9]).await?;
        let length = usize::from(packet[8]);
        let payload = packet
            .get_mut(9..9 + length)
            .ok_or(VncError::ResourceLimit)?;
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
pub enum ServerMsg {
    FramebufferUpdate(u16),
    Datagram([u8; 32]),
    Replay { epoch: u64, first: u64, count: u16 },
    EndOfContinuousUpdates,
    Fence(Fence),
    Bell,
    ServerCutText(String),
}

impl ServerMsg {
    pub async fn read(tag: u8, reader: &mut impl TextRead) -> RfbResult<Self> {
        match tag {
            0 => {
                reader.read_u8().await?;
                Ok(Self::FramebufferUpdate(reader.read_u16().await?))
            }
            2 => Ok(Self::Bell),
            3 => {
                reader.read_exact(&mut [0; 3]).await?;
                reader.read_text(TEXT_BYTES).await.map(Self::ServerCutText)
            }
            250 => {
                let mut offer = [0; 32];
                reader.read_exact(&mut offer).await?;
                Ok(Self::Datagram(offer))
            }
            251 => Ok(Self::Replay {
                epoch: reader.read_u64().await?,
                first: reader.read_u64().await?,
                count: reader.read_u16().await?,
            }),
            150 => Ok(Self::EndOfContinuousUpdates),
            248 => Fence::read(reader).await.map(Self::Fence),
            _ => Err(VncError::WrongServerMessage),
        }
    }
}
