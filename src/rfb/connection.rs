use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::auth::Greeting;
use super::codec::{Desktop, Path};
use super::datagram::{Channel, Order, Receipt, Update};
use super::display::Updates;
use super::input::InputReceiver;
use super::memory::PayloadRead;
use super::protocol::{PacketSink, PictureMode, ServerMsg};
use super::{Credentials, Display, Input, VncError};
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;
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
        let socket = TcpStream::connect((address.as_ref(), port)).await.ok()?;
        let ready = Greeting::read(socket).await.ok()?;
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
        let address = self.address.clone();
        let port = self.port.get();
        let warm = Prepared::wait(address, port, claimed);
        let greeting = tokio::spawn(async move {
            let limit = Duration::from_secs(10);
            tokio::time::timeout(limit, warm).await.ok().flatten()
        });
        self.prepared = Some(Prepared {
            claim,
            greeting: AbortOnDropHandle::new(greeting),
        });
    }

    async fn connect(&self, prepared: Option<Prepared>) -> Result<Greeting, VncError> {
        if let Some(slot) = prepared {
            let _ = slot.claim.send(());
            if let Some(ready) = slot.greeting.await? {
                tracing::info!("Using prepared RFB connection");
                return Ok(ready);
            }
            tracing::info!("Prepared RFB connection expired");
        }
        let endpoint = (self.address.as_ref(), self.port.get());
        Greeting::read(TcpStream::connect(endpoint).await?).await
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
    pub(crate) fn open(mut self, repaint: impl Fn() + Send + Sync + 'static) -> Connection {
        let display = Display::new(Arc::new(repaint));
        let prepared = self.target.prepared.take();
        Connection::spawn(Arc::new(self), display, prepared)
    }

    async fn run(
        &self,
        input: InputReceiver,
        display: &Arc<Display>,
        prepared: Option<Prepared>,
    ) -> Result<(), VncError> {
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
        let desktop = Desktop::new(screen);
        let (reader, writer) = tokio::io::split(stream);
        let writer = Arc::new(Mutex::new(BufWriter::new(writer)));
        let outgoing = input.write_to(writer.clone(), display.clone());
        let sending = AbortOnDropHandle::new(tokio::spawn(outgoing));

        let mut decoder = Decoder {
            reader: BufReader::new(reader),
            desktop,
            display,
            channel,
            epoch: 0,
            decoded: 0,
            previews: SmallVec::new(),
        };
        let receiving = decoder.receive(writer.as_ref());
        tokio::select! {
            result = receiving => result,
            result = sending => result?,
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

struct Decoder<'a, R> {
    reader: R,
    desktop: Desktop,
    display: &'a Display,
    channel: Channel,
    epoch: u64,
    decoded: u64,
    previews: SmallVec<[(u64, Vec<u8>); 2]>,
}

impl<R: PayloadRead> Decoder<'_, R> {
    async fn receive(&mut self, writer: &impl PacketSink) -> Result<(), VncError> {
        loop {
            tokio::select! {
                tag = self.reader.read_u8() => self.dispatch(tag?, writer).await?,
                Some(update) = self.channel.receive() => self.apply(update).await?,
            }
        }
    }

    async fn dispatch(&mut self, tag: u8, writer: &impl PacketSink) -> Result<(), VncError> {
        use ServerMsg::*;
        match ServerMsg::read(tag, &mut self.reader).await? {
            FramebufferUpdate(count) => self.frame(count).await?,
            Datagram(offer) => self.channel.open(&offer, writer).await?,
            EndOfContinuousUpdates => self.display.end_continuous(self.desktop.frame.size),
            ServerCutText(text) => self.display.clipboard(text),
            Fence(fence) => self.respond(fence, writer).await?,
            Bell => {}
        }
        Ok(())
    }

    async fn respond(
        &self,
        mut fence: super::protocol::Fence,
        writer: &impl PacketSink,
    ) -> Result<(), VncError> {
        let Some((packet, end)) = fence.reply() else {
            return Ok(());
        };
        if let Some(end) = end {
            self.channel.receipt(Receipt::Fence(end)).await;
        }
        writer.send(packet).await?;
        Ok(())
    }

    async fn apply(&mut self, mut update: Update) -> Result<(), VncError> {
        if update.epoch != self.epoch {
            return Ok(());
        }
        if self.stage(&mut update).await.is_err() {
            self.desktop.frame.discard();
            self.previews.clear();
            self.channel.receipt(Receipt::Reset).await;
            return Ok(());
        }
        if update.order == Order::Preview || self.previews.is_empty() {
            self.display.commit(&mut self.desktop.frame)?;
        }
        self.channel.receipt(Receipt::Frame(update)).await;
        Ok(())
    }

    async fn stage(&mut self, update: &mut Update) -> Result<(), VncError> {
        let sequence = update.sequence;
        match update.order {
            Order::Preview => {
                let at = self.previews.partition_point(|(id, _)| *id < sequence);
                let data = std::mem::take(&mut update.data);
                self.previews.insert(at, (sequence, data));
                return self.overlay().await;
            }
            Order::Independent => {
                self.overlay().await?;
                self.previews.retain(|(id, _)| *id > sequence);
            }
            _ if sequence != self.decoded + 1 => return Err(VncError::InvalidImageData),
            Order::Replay => {
                if self.previews.first().is_none_or(|(id, _)| *id != sequence) {
                    return Err(VncError::InvalidImageData);
                }
                update.data = self.previews.remove(0).1;
            }
            Order::Sequential => {}
        }
        let replay = update.order == Order::Replay;
        self.desktop.datagram(&update.data, replay).await?;
        self.decoded = sequence;
        Ok(())
    }

    async fn overlay(&mut self) -> Result<(), VncError> {
        for (_, data) in &self.previews {
            self.desktop.datagram(data, true).await?;
        }
        Ok(())
    }

    async fn frame(&mut self, count: u16) -> Result<(), VncError> {
        self.epoch += 1;
        self.overlay().await?;
        self.previews.clear();
        self.channel.receipt(Receipt::Desktop(self.epoch)).await;
        let schedule = |request| self.display.schedule(request);
        let path = Path::Ordered(&schedule);
        self.desktop.update(&mut self.reader, count, path).await?;
        self.display.commit(&mut self.desktop.frame)
    }
}
