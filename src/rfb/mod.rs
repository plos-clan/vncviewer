mod auth;
mod codec;
mod connection;
mod datagram;
mod display;
mod error;
mod events;
mod framebuffer;
mod input;
mod memory;
mod protocol;
mod timing;

pub(crate) use auth::Credentials;
pub(crate) use connection::{Connection, ConnectionRequest, Target};
use display::Display;
use error::VncError;
pub(crate) use events::{KeyStroke, Pointer, PointerInput};
pub(crate) use input::Input;
pub(crate) use protocol::PictureMode;

type RfbResult<T> = Result<T, VncError>;
