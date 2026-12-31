use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::auth::Greeting;
use super::codec::{Codecs, Path};
use super::datagram::{Channel, Order, Position, Receipt, Update};
use super::framebuffer::Framebuffer;
use super::input::InputReceiver;
use super::memory::{BUFFER_BYTES, Buffer, PayloadRead, ReadAhead};
use super::protocol::{PacketSink, PictureMode, ServerMsg};
use super::timing::Route;
use super::{Credentials, Display, Input, RfbResult, VncError};
use tokio::io::{AsyncReadExt, BufWriter};
use tokio::sync::{Mutex, oneshot};
use tokio_util::task::AbortOnDropHandle;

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

pub(crate) struct Target {
    address: Arc<str>,
    port: NonZeroU16,
    prepared: Option<Prepared>,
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

    pub(crate) fn preconnect(address: &str, port: NonZeroU16) -> Self {
        let mut target = Self::new(address, port);
        let (claim, claimed) = oneshot::channel();
        let warm = Prepared::wait(target.address.clone(), port.get(), claimed);
        let greeting = tokio::spawn(async move {
            let limit = Duration::from_secs(10);
            tokio::time::timeout(limit, warm).await.ok().flatten()
        });
        target.prepared = Some(Prepared {
            claim,
            greeting: AbortOnDropHandle::new(greeting),
        });
        target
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

impl ConnectionRequest {
    pub(crate) fn open<F>(mut self, repaint: F) -> Connection
    where
        F: Fn() + Send + Sync + 'static,
    {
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
        let outbound = writer.clone();
        let mut decoder = Decoder {
            reader: ReadAhead::start(reader),
            codecs: Codecs::default(),
            envelope: Buffer::default(),
            frame: Framebuffer::new(screen),
            display: display.clone(),
            channel,
            position: Position::default(),
        };
        let (_cancel, stopped) = oneshot::channel::<()>();
        let runtime = tokio::runtime::Handle::current();
        let receive = async move {
            tokio::select! {
                _ = stopped => Ok(()),
                result = decoder.receive(writer.as_ref()) => result,
            }
        };
        let receiving = tokio::task::spawn_blocking(move || runtime.block_on(receive));
        tokio::select! {
            result = receiving => result?,
            result = input.write_to(&outbound, display.as_ref()) => result,
        }
    }
}

pub(crate) struct Connection {
    pub(crate) input: Input,
    pub(crate) display: Arc<Display>,
    request: Arc<ConnectionRequest>,
    _worker: AbortOnDropHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.input.finish();
    }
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

    pub(crate) fn reopen(&mut self) {
        tracing::info!("Opening a fresh VNC session after background suspension");
        *self = Self::spawn(self.request.clone(), self.display.restart(), None);
    }
}

struct Decoder {
    reader: ReadAhead,
    codecs: Codecs,
    envelope: Buffer,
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
                update = self.channel.receive() => self.apply(update?).await?,
            }
        }
    }

    async fn dispatch(&mut self, tag: u8, writer: &impl PacketSink) -> RfbResult<()> {
        use ServerMsg::*;
        match ServerMsg::read(tag, &mut self.reader).await? {
            FramebufferUpdate(count) => self.frame(count).await.inspect_err(|error| {
                let position = self.position;
                let batch = self.frame.batch;
                tracing::warn!(?position, ?batch, count, %error, "TCP update rejected");
            })?,
            Replay {
                epoch,
                first,
                count,
            } => self
                .replay(epoch, first, count)
                .await
                .inspect_err(|error| {
                    tracing::warn!(epoch, first, count, %error, "TCP replay rejected");
                })?,
            Datagram(offer) => self.channel.negotiate(&offer, writer).await?,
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
        let epoch = update.epoch;
        let sequence = update.sequence;
        let current = epoch == self.position.epoch && sequence > self.position.decoded;
        let start = Instant::now();
        if current && let Err(error) = self.stage(&update).await {
            let screen = self.frame.size.dimensions();
            tracing::warn!(epoch, sequence, ?screen, %error, "UDP update rejected");
            if !error.recoverable() {
                return Err(error);
            }
            self.frame.discard();
            self.channel.receipt(Receipt::Reset(update)).await;
            return Ok(());
        }
        if current && update.order != Order::Delivered {
            let position = Position {
                epoch,
                decoded: sequence,
            };
            let route = Route::Media {
                receive: update.span,
                queue: start.saturating_duration_since(update.received),
            };
            self.publish(start, position, route)?;
        }
        let receipt = Receipt::Frame(update, self.position);
        self.channel.receipt(receipt).await;
        Ok(())
    }

    async fn stage(&mut self, update: &Update) -> RfbResult<()> {
        let sequence = update.sequence;
        let path = match update.order {
            Order::Preview => Path::Preview,
            Order::Independent => Path::Media,
            _ if sequence != self.position.decoded + 1 => {
                let decoded = self.position.decoded;
                return Err(VncError::MissingReference {
                    decoded,
                    actual: sequence,
                });
            }
            Order::Delivered => {
                self.position.decoded = sequence;
                return Ok(());
            }
            Order::Sequential => Path::Media,
        };
        let data = self
            .codecs
            .unpack(&mut self.envelope, &update.data, BUFFER_BYTES)?;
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
        let start = Instant::now();
        self.reader.wait = Duration::ZERO;
        let range = self.position.replay_range(epoch, first, count)?;
        let decoded = self.position.decoded;
        let mut buffer = Buffer::default();
        let mut remaining = BUFFER_BYTES;
        for sequence in range {
            let length = self.reader.read_u32().await? as usize;
            if length > remaining {
                return Err(VncError::ReplaySize { length, remaining });
            }
            let packet = self.reader.payload(length, &mut buffer).await?;
            if sequence <= decoded {
                remaining -= length;
                continue;
            }
            let data = self.codecs.unpack(&mut self.envelope, packet, remaining)?;
            remaining -= length.max(data.len());
            self.codecs
                .datagram(&mut self.frame, data, Path::Replay)
                .await?;
            self.position.decoded = sequence;
        }
        self.publish(start, self.position, Route::Replay(self.reader.wait))?;
        self.advance().await;
        Ok(())
    }

    fn publish(&mut self, start: Instant, pos: Position, route: Route) -> RfbResult<()> {
        let commit = Instant::now();
        let ready = self.frame.finish()?;
        let stages = route.complete(pos, start, commit);
        self.display.commit(ready, stages);
        Ok(())
    }

    async fn advance(&mut self) {
        self.position.epoch += 1;
        self.channel.receipt(Receipt::Desktop(self.position)).await;
    }

    async fn frame(&mut self, count: u16) -> RfbResult<()> {
        self.advance().await;
        let start = Instant::now();
        self.reader.wait = Duration::ZERO;
        let schedule = |request| self.display.schedule(request);
        let path = Path::Ordered(&schedule);
        self.codecs
            .update(&mut self.frame, &mut self.reader, count, path)
            .await?;
        self.publish(start, self.position, Route::Ordered(self.reader.wait))
    }
}
