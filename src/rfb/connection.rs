use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::auth::Greeting;
use super::codec::{Codecs, Envelope, Path};
use super::datagram::{Channel, Order, Position, Receipt, Update};
use super::display::Updates;
use super::framebuffer::Framebuffer;
use super::input::InputReceiver;
use super::memory::{BUFFER_BYTES, Buffer, PayloadRead, ReadAhead};
use super::protocol::{PacketSink, PictureMode, ServerMsg};
use super::{Credentials, Display, Input, RfbResult, VncError};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, oneshot};
use tokio_util::task::AbortOnDropHandle;

pub(crate) struct Target {
    address: Arc<str>,
    port: NonZeroU16,
    prepared: Option<Prepared>,
}

struct Prepared {
    claim: oneshot::Sender<()>,
    greeting: AbortOnDropHandle<Option<Greeting>>,
}

impl Prepared {
    async fn wait(
        address: Arc<str>,
        port: u16,
        mut claimed: oneshot::Receiver<()>,
    ) -> Option<Greeting> {
        let ready = Greeting::connect(&address, port).await.ok()?;
        let mut byte = [0];
        let pending = tokio::select! {
            result = &mut claimed => return result.ok().map(|_| ready),
            result = ready.stream.peek(&mut byte) => result.ok()?,
        };
        if pending == 0 {
            return None;
        }
        claimed.await.ok()?;
        Some(ready)
    }
}

impl Target {
    pub(crate) fn new(address: &str, port: NonZeroU16) -> Self {
        Self {
            address: address.into(),
            port,
            prepared: None,
        }
    }

    pub(crate) fn matches(&self, address: &str, port: NonZeroU16) -> bool {
        self.address.as_ref() == address && self.port == port
    }

    pub(crate) fn prepare(&mut self) {
        if self
            .prepared
            .as_ref()
            .is_some_and(|slot| !slot.claim.is_closed())
        {
            return;
        }
        let (claim, claimed) = oneshot::channel();
        let warm = Prepared::wait(self.address.clone(), self.port.get(), claimed);
        tracing::debug!("Starting RFB negotiation before authentication");
        let greeting = tokio::spawn(async move {
            let limit = Duration::from_secs(10);
            tokio::time::timeout(limit, warm).await.ok().flatten()
        });
        self.prepared = Some(Prepared {
            claim,
            greeting: AbortOnDropHandle::new(greeting),
        });
    }

    async fn connect(&self, prepared: Option<Prepared>) -> RfbResult<Greeting> {
        if let Some(slot) = prepared {
            let _ = slot.claim.send(());
            if let Some(ready) = slot.greeting.await? {
                tracing::info!("Using prepared RFB connection");
                return Ok(ready);
            }
            tracing::info!("Prepared RFB connection expired");
        }
        Greeting::connect(&self.address, self.port.get()).await
    }
}

pub(crate) struct ConnectionRequest {
    pub(crate) target: Target,
    pub(crate) credentials: Credentials,
    pub(crate) picture: PictureMode,
}

pub(crate) struct Connection {
    pub(crate) input: Input,
    display: Arc<Display>,
    request: Arc<ConnectionRequest>,
    _worker: AbortOnDropHandle<()>,
}

impl Connection {
    fn spawn(
        request: Arc<ConnectionRequest>,
        display: Display,
        prepared: Option<Prepared>,
    ) -> Self {
        let display = Arc::new(display);
        let output = display.clone();
        let (overflow, failed) = oneshot::channel();
        let (input, outbound) = Input::channel(overflow);
        let endpoint = request.clone();
        let worker = tokio::spawn(async move {
            let result = tokio::select! {
                Ok(()) = failed => Err(VncError::InputOverflow),
                result = endpoint.run(outbound, &output, prepared) => result,
            };
            if let Err(error) = result {
                tracing::error!("VNC connection failed: {error}");
                output.fail(error.to_string());
            }
        });

        Self {
            input,
            display,
            request,
            _worker: AbortOnDropHandle::new(worker),
        }
    }

    pub(crate) fn set_visible(&mut self, visible: bool) {
        if self.display.set_visible(visible).is_err() {
            self.reopen();
        }
    }

    fn reopen(&mut self) {
        tracing::info!("Opening a fresh VNC session after background suspension");
        *self = Self::spawn(self.request.clone(), self.display.restart(), None);
    }

    pub(crate) fn take(&mut self) -> Updates {
        if let Ok(updates) = self.display.take() {
            return updates;
        }
        self.reopen();
        self.display.take().unwrap_or_default()
    }
}

impl ConnectionRequest {
    pub fn open(mut self, repaint: impl Fn() + Send + Sync + 'static) -> Connection {
        let display = Display::new(Arc::new(repaint));
        let prepared = self.target.prepared.take();
        Connection::spawn(Arc::new(self), display, prepared)
    }

    async fn run(
        &self,
        input: InputReceiver,
        display: &Arc<Display>,
        prepared: Option<Prepared>,
    ) -> RfbResult<()> {
        let started = Instant::now();
        let greeting = self.target.connect(prepared).await?;
        let negotiated = started.elapsed();
        let channel = Channel::Pending {
            remote: greeting.stream.peer_addr()?,
            inputs: input.queue.clone(),
        };
        let address = &self.target.address;
        let mut stream = self.credentials.authenticate(greeting, address).await?;
        let authenticated = started.elapsed();
        let screen = self.picture.initialize(&mut stream).await?;
        let requested = started.elapsed();
        tracing::info!(
            negotiation = ?negotiated,
            authentication = ?(authenticated - negotiated),
            initialization = ?(requested - authenticated),
            "First framebuffer requested"
        );
        let (reader, writer) = tokio::io::split(stream);
        let writer = Arc::new(Mutex::new(BufWriter::new(writer)));
        let outgoing = input.write_to(writer.clone(), display.clone());
        let sending = AbortOnDropHandle::new(tokio::spawn(outgoing));

        let mut decoder = Decoder {
            reader: ReadAhead::start(reader),
            codecs: Codecs::default(),
            envelope: Envelope::default(),
            frame: Framebuffer::new(screen),
            display: display.clone(),
            channel,
            position: Position::default(),
        };
        let (cancel, stopped) = oneshot::channel::<()>();
        let runtime = tokio::runtime::Handle::current();
        let receiving = tokio::task::spawn_blocking(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => Ok(()),
                    result = decoder.receive(writer.as_ref()) => result,
                }
            })
        });
        tokio::select! {
            result = receiving => result?,
            result = sending => {
                drop(cancel);
                result?
            }
        }
    }
}

impl<W: AsyncWrite + Unpin> PacketSink for Mutex<W> {
    async fn send(&self, packet: &[u8]) -> std::io::Result<()> {
        let mut writer = self.lock().await;
        writer.write_all(packet).await?;
        writer.flush().await
    }
}

struct Decoder {
    reader: ReadAhead,
    codecs: Codecs,
    envelope: Envelope,
    frame: Framebuffer,
    display: Arc<Display>,
    channel: Channel,
    position: Position,
}

impl Decoder {
    async fn receive(&mut self, writer: &impl PacketSink) -> RfbResult<()> {
        loop {
            tokio::select! {
                tag = self.reader.read_u8() => self.dispatch(tag?, writer).await?,
                Some(update) = self.channel.receive() => self.apply(update).await?,
            }
        }
    }

    async fn dispatch(&mut self, tag: u8, writer: &impl PacketSink) -> RfbResult<()> {
        use ServerMsg::*;
        match ServerMsg::read(tag, &mut self.reader).await? {
            FramebufferUpdate(count) => self.frame(count).await?,
            Replay {
                epoch,
                first,
                count,
            } => self.replay(epoch, first, count).await?,
            Datagram(offer) => self.channel.open(&offer, writer).await?,
            EndOfContinuousUpdates => self.display.end_continuous(self.frame.size),
            ServerCutText(text) => self.display.clipboard(text),
            Fence(fence) => self.respond(fence, writer).await?,
            Bell => {}
        }
        Ok(())
    }

    async fn respond(
        &mut self,
        mut fence: super::protocol::Fence,
        writer: &impl PacketSink,
    ) -> RfbResult<()> {
        let Some((packet, end)) = fence.reply() else {
            return Ok(());
        };
        if let Some(end) = end {
            self.channel.receipt(Receipt::Fence(end)).await;
        }
        writer.send(packet).await?;
        Ok(())
    }

    async fn apply(&mut self, update: Update) -> RfbResult<()> {
        if update.epoch != self.position.epoch {
            return Ok(());
        }
        if update.sequence <= self.position.decoded {
            return Ok(());
        }
        if self.stage(&update).await.is_err() {
            self.frame.discard();
            self.channel.receipt(Receipt::Reset).await;
            return Ok(());
        }
        if update.order != Order::Delivered {
            self.display.commit(&mut self.frame)?;
        }
        self.channel
            .receipt(Receipt::Frame(update, self.position))
            .await;
        Ok(())
    }

    async fn stage(&mut self, update: &Update) -> RfbResult<()> {
        let sequence = update.sequence;
        let path = match update.order {
            Order::Preview => Path::Preview,
            Order::Independent => Path::Media,
            _ if sequence != self.position.decoded + 1 => {
                return Err(VncError::InvalidImageData);
            }
            Order::Delivered => {
                self.position.decoded = sequence;
                return Ok(());
            }
            Order::Sequential => Path::Media,
        };
        let data = self.envelope.unpack(&update.data)?;
        self.codecs.datagram(&mut self.frame, data, path).await?;
        if update.order != Order::Preview {
            self.position.decoded = sequence;
        }
        Ok(())
    }

    async fn replay(&mut self, epoch: u64, first: u64, count: u16) -> RfbResult<()> {
        if !matches!(self.channel, Channel::Connected { .. }) {
            return Err(VncError::WrongServerMessage);
        }
        let range = self.position.replay(epoch, first, count)?;
        let decoded = self.position.decoded;
        let mut buffer = Buffer::default();
        let mut remaining = BUFFER_BYTES;
        for sequence in range {
            let size = self.reader.read_u32().await? as usize;
            remaining = remaining.checked_sub(size).ok_or(VncError::ResourceLimit)?;
            let packet = self.reader.payload(size, &mut buffer).await?;
            if sequence <= decoded {
                continue;
            }
            let data = self.envelope.unpack(packet)?;
            let extra = data.len().saturating_sub(size);
            remaining = remaining
                .checked_sub(extra)
                .ok_or(VncError::ResourceLimit)?;
            self.codecs
                .datagram(&mut self.frame, data, Path::Replay)
                .await?;
            self.position.decoded = sequence;
        }
        self.advance().await;
        self.display.commit(&mut self.frame)
    }

    async fn advance(&mut self) {
        self.position.epoch += 1;
        self.channel.receipt(Receipt::Desktop(self.position)).await;
    }

    async fn frame(&mut self, count: u16) -> RfbResult<()> {
        self.advance().await;
        let schedule = |request| self.display.schedule(request);
        let path = Path::Ordered(&schedule);
        self.codecs
            .update(&mut self.frame, &mut self.reader, count, path)
            .await?;
        self.display.commit(&mut self.frame)
    }
}
