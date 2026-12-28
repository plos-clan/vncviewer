mod vencrypt;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};

use super::memory::{METADATA_BYTES, TextRead};
use super::{RfbResult, VncError};
use vencrypt::{VeNCrypt, VncStream};

const NONE: u8 = 1;
const PASSWORD: u8 = 2;
const VENCRYPT: u8 = 19;

enum Security {
    None,
    VncPassword([u8; 16]),
    VeNCrypt,
}

pub(super) struct Greeting {
    pub stream: TcpStream,
    version: Version,
    security: Security,
}

impl Greeting {
    async fn dial(address: &str, port: u16) -> std::io::Result<TcpStream> {
        if let Ok(ip) = address.parse() {
            return TcpStream::connect(SocketAddr::new(ip, port)).await;
        }
        let addresses = lookup_host((address, port)).await?;
        let mut preferred = SmallVec::<[SocketAddr; 4]>::new();
        let mut alternate = SmallVec::<[SocketAddr; 4]>::new();
        for addr in addresses {
            if preferred
                .first()
                .is_none_or(|a| a.is_ipv4() == addr.is_ipv4())
            {
                preferred.push(addr);
            } else {
                alternate.push(addr);
            }
        }
        if alternate.is_empty() {
            return TcpStream::connect(preferred.as_slice()).await;
        }
        let first = TcpStream::connect(preferred.as_slice());
        let second = TcpStream::connect(alternate.as_slice());
        tokio::pin!(first, second);
        let delay = Duration::from_millis(250);
        let waiting = tokio::time::timeout(delay, &mut first);
        if let Ok(result) = waiting.await {
            return match result {
                Ok(socket) => Ok(socket),
                Err(_) => second.await,
            };
        }
        let (result, other) = tokio::select! {
            socket = &mut first => (socket, second),
            socket = &mut second => (socket, first),
        };
        match result {
            Ok(socket) => Ok(socket),
            Err(_) => other.await,
        }
    }

    pub async fn connect(address: &str, port: u16) -> RfbResult<Self> {
        let started = Instant::now();
        let mut stream = Self::dial(address, port).await?;
        let connected = started.elapsed();
        stream.set_nodelay(true)?;
        #[cfg(target_os = "linux")]
        {
            let socket = socket2::SockRef::from(&stream);
            let _ = socket.set_tcp_notsent_lowat(1);
            let _ = socket.set_tcp_thin_linear_timeouts(true);
        }
        let mut banner = [0; 12];
        stream.read_exact(&mut banner).await?;
        let announced = started.elapsed();
        let valid = banner.starts_with(b"RFB ")
            && banner[7] == b'.'
            && banner[11] == b'\n'
            && banner[4..7].iter().all(u8::is_ascii_digit)
            && banner[8..11].iter().all(u8::is_ascii_digit);
        if !valid {
            let banner = banner.escape_ascii();
            let reason = format!("Invalid RFB protocol banner: {banner}");
            return Err(VncError::General(reason));
        }
        let version = match &banner {
            b"RFB 003.007\n" => Version::V3_7,
            b"RFB 003.008\n" => Version::V3_8,
            _ => Version::V3_3,
        };
        let security = version.negotiate(&mut stream).await?;
        tracing::debug!(
            connect = ?connected,
            banner = ?(announced - connected),
            security = ?(started.elapsed() - announced),
            "RFB greeting received"
        );
        Ok(Self {
            stream,
            version,
            security,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    V3_3,
    V3_7,
    V3_8,
}

impl Version {
    async fn negotiate(self, stream: &mut TcpStream) -> RfbResult<Security> {
        let banner = match self {
            Self::V3_3 => b"RFB 003.003\n",
            Self::V3_7 => b"RFB 003.007\n",
            Self::V3_8 => b"RFB 003.008\n",
        };
        stream.write_all(banner).await?;
        let method = if self == Self::V3_3 {
            match stream.read_u32().await? {
                0 => {
                    let reason = stream.read_text(METADATA_BYTES).await?;
                    return Err(VncError::General(reason));
                }
                1 => NONE,
                2 => PASSWORD,
                code => return Err(VncError::SecurityType(code)),
            }
        } else {
            let count = stream.read_u8().await?;
            if count == 0 {
                return Err(VncError::General(stream.read_text(METADATA_BYTES).await?));
            }
            let mut buffer = [0; u8::MAX as usize];
            let offered = &mut buffer[..usize::from(count)];
            stream.read_exact(offered).await?;
            let preferred = [NONE, VENCRYPT, PASSWORD];
            let kind = preferred.into_iter().find(|kind| offered.contains(kind));
            kind.ok_or_else(|| VncError::General("Unsupported security types".into()))?
        };
        match method {
            NONE => return Ok(Security::None),
            VENCRYPT => return Ok(Security::VeNCrypt),
            PASSWORD if self != Self::V3_3 => stream.write_u8(PASSWORD).await?,
            PASSWORD => {}
            other => return Err(VncError::SecurityType(other.into())),
        }
        let mut challenge = [0; 16];
        stream.read_exact(&mut challenge).await?;
        Ok(Security::VncPassword(challenge))
    }
}

#[derive(Default)]
pub(crate) struct Credentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Credentials {
    pub(super) async fn authenticate(
        &self,
        greeting: Greeting,
        hostname: &str,
    ) -> RfbResult<VncStream<TcpStream>> {
        let Greeting {
            mut stream,
            version,
            security,
        } = greeting;
        if matches!(security, Security::None) && version != Version::V3_3 {
            stream.write_u8(NONE).await?;
        }
        let mut stream = match security {
            Security::None if version != Version::V3_8 => {
                return Ok(VncStream::Left(stream));
            }
            Security::VeNCrypt => {
                stream.write_u8(VENCRYPT).await?;
                VeNCrypt::connect(self, stream, hostname).await?
            }
            Security::VncPassword(mut challenge) => {
                self.respond(&mut challenge)?;
                stream.write_all(&challenge).await?;
                VncStream::Left(stream)
            }
            Security::None => VncStream::Left(stream),
        };
        let status = stream.read_u32().await?;
        if status == 0 {
            return Ok(stream);
        }
        let reason = match version {
            Version::V3_8 => stream.read_text(METADATA_BYTES).await?,
            _ => "Authentication failed".into(),
        };
        Err(VncError::General(reason))
    }

    async fn write_plain<S>(&self, stream: &mut S) -> RfbResult<()>
    where
        S: AsyncWrite + Unpin,
    {
        let username = self.username.as_ref().ok_or(VncError::MissingUsername)?;
        let password = self.password.as_ref().ok_or(VncError::MissingPassword)?;
        let length = |text: &str| {
            u32::try_from(text.len())
                .map(u32::to_be_bytes)
                .map_err(|_| VncError::General("Credential is too long".into()))
        };
        let mut header = [0; 8];
        header[..4].copy_from_slice(&length(username)?);
        header[4..].copy_from_slice(&length(password)?);
        stream.write_all(&header).await?;
        stream.write_all(username.as_bytes()).await?;
        stream.write_all(password.as_bytes()).await?;
        stream.flush().await?;
        tracing::trace!("Sent Plain authentication credentials");
        Ok(())
    }

    fn respond(&self, challenge: &mut [u8; 16]) -> RfbResult<()> {
        let password = self.password.as_deref().ok_or(VncError::MissingPassword)?;
        let mut key = [0; 8];
        for (target, source) in key.iter_mut().zip(password.bytes()) {
            *target = source.reverse_bits();
        }
        let cipher = Des::new(&key.into());
        for block in challenge.as_chunks_mut::<8>().0 {
            cipher.encrypt_block(block.into());
        }
        Ok(())
    }
}
