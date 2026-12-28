use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use xkeysym::Keysym;

use super::{RfbResult, VncError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pointer {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) buttons: u8,
}

impl Pointer {
    pub(super) fn packet(self) -> [u8; 8] {
        let mut payload = [5, self.buttons, 0, 0, 0, 0, 0, 0];
        payload[2..4].copy_from_slice(&self.x.to_be_bytes());
        payload[4..6].copy_from_slice(&self.y.to_be_bytes());
        payload
    }
}

pub(crate) trait PointerInput {
    fn pointer(&self) -> Option<Pointer>;
    fn set_pointer(&mut self, pointer: Pointer);

    fn release_buttons(&mut self) {
        if let Some(pointer) = self.pointer().filter(|pointer| pointer.buttons != 0) {
            let released = Pointer {
                buttons: 0,
                ..pointer
            };
            self.set_pointer(released);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyStroke {
    Down(Keysym),
    Up(Keysym),
    Tap(Keysym),
    Repeat(Keysym),
}

impl KeyStroke {
    pub(super) fn encode(self, packet: &mut [u8; 16]) -> &[u8] {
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InputEvent {
    Key(KeyStroke),
    Motion { point: Pointer, serial: Option<u64> },
    Buttons(Pointer),
    Clipboard(Arc<String>),
}

impl InputEvent {
    pub async fn write(self, writer: &mut (impl AsyncWrite + Unpin)) -> RfbResult<()> {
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
