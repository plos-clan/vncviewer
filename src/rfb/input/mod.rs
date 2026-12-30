mod history;

use smallvec::SmallVec;
use std::future::poll_fn;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{Notify, oneshot, watch};

use super::events::{InputEvent, KeyStroke, Pointer, PointerInput};
use super::memory::TEXT_BYTES;
use super::protocol::{InputPacket, PacketSink, UpdateCommand};
use super::{RfbResult, VncError};
use history::History;
use xkeysym::Keysym;

const QUEUE_BYTES: usize = TEXT_BYTES * 2;
const GRACE: Duration = Duration::from_millis(120);

pub(super) trait UpdateSource {
    async fn next_request(&self) -> UpdateCommand;
}

struct Repeat {
    key: Keysym,
    expires: Instant,
}

#[derive(Default)]
struct Samples {
    motion: Option<Pointer>,
    repeat: Option<Repeat>,
}

pub(crate) struct Input {
    queue: Weak<InputQueue>,
    overflow: Option<oneshot::Sender<()>>,
    samples: Samples,
    pointer: Option<Pointer>,
    deferred: Option<SmallVec<[InputEvent; 4]>>,
}

impl Input {
    pub(super) fn channel(overflow: oneshot::Sender<()>) -> (Self, InputReceiver) {
        let queue = Arc::<InputQueue>::default();
        let input = Self {
            queue: Arc::downgrade(&queue),
            overflow: Some(overflow),
            samples: Samples::default(),
            pointer: None,
            deferred: None,
        };
        let receiver = InputReceiver {
            queue,
            batch: Vec::new(),
        };
        (input, receiver)
    }

    pub(crate) fn key(&mut self, stroke: KeyStroke) {
        if let KeyStroke::Repeat(key) = stroke {
            let expires = Instant::now() + GRACE;
            self.samples.repeat = Some(Repeat { key, expires });
        } else {
            self.publish(InputEvent::Key(stroke));
        }
    }

    pub(crate) fn cancel_repeat(&mut self, symbol: Keysym) {
        let matches = |r: &mut Repeat| r.key == symbol;
        self.samples.repeat.take_if(matches);
        if let Some(queue) = self.queue.upgrade() {
            queue.backlog.lock().unwrap().pending.take_if(matches);
        }
    }

    pub(crate) fn flush_samples(&mut self) {
        if self.deferred.is_some() {
            return;
        }
        if self.samples.motion.is_some() || self.samples.repeat.is_some() {
            let samples = mem::take(&mut self.samples);
            self.send(samples, []);
        }
    }

    pub(crate) fn defer(&mut self) {
        self.flush_samples();
        self.deferred.get_or_insert_default();
    }

    pub(crate) fn resume(&mut self, text: Option<Arc<String>>) {
        let text = text.filter(|s| s.len() <= TEXT_BYTES);
        let clipboard = text.map(InputEvent::Clipboard);
        if let Some(pending) = self.deferred.take() {
            let batch = clipboard.into_iter().chain(pending);
            self.send(Samples::default(), batch);
        } else if let Some(event) = clipboard {
            self.publish(event);
        }
    }

    pub(super) fn finish(&mut self) {
        const TIMEOUT: Duration = Duration::from_millis(250);
        self.resume(None);
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let mut backlog = queue.backlog.lock().unwrap();
        backlog.pending = None;
        let motion = matches!(backlog.events.as_slice(), [InputEvent::Motion { .. }]);
        if backlog.used == 0 || motion && backlog.used == size_of::<InputEvent>() {
            return;
        }
        let (done, flushed) = mpsc::channel();
        backlog.drained = Some(done);
        drop(backlog);
        queue.ready.notify_one();
        drop(queue);
        if let Err(mpsc::RecvTimeoutError::Timeout) = flushed.recv_timeout(TIMEOUT) {
            tracing::warn!("Timed out flushing final input");
        }
    }

    fn publish(&mut self, event: InputEvent) {
        let samples = mem::take(&mut self.samples);
        let Some(deferred) = &mut self.deferred else {
            return self.send(samples, [event]);
        };
        if size_of_val(deferred.as_slice()) >= QUEUE_BYTES {
            return self.close_on_overflow();
        }
        if let Some(point) = samples.motion {
            deferred.push(InputEvent::Motion {
                point,
                serial: None,
            });
        }
        deferred.push(event);
    }

    fn send(&mut self, samples: Samples, events: impl IntoIterator<Item = InputEvent>) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        if queue.publish(samples, events).is_err() {
            self.close_on_overflow();
        }
    }

    fn close_on_overflow(&mut self) {
        self.queue = Weak::new();
        if let Some(overflow) = self.overflow.take() {
            let _ = overflow.send(());
        }
    }
}

impl PointerInput for Input {
    fn pointer(&self) -> Option<Pointer> {
        self.pointer
    }

    fn set_pointer(&mut self, pointer: Pointer) {
        let previous = self.pointer.replace(pointer);
        if previous == Some(pointer) {
            return;
        }
        if pointer.buttons == previous.map_or(0, |sample| sample.buttons) {
            self.samples.motion = Some(pointer);
        } else {
            self.publish(InputEvent::Buttons(pointer));
        }
    }
}

#[derive(Default)]
struct Backlog {
    history: History,
    events: Vec<InputEvent>,
    used: usize,
    pending: Option<Repeat>,
    drained: Option<mpsc::Sender<()>>,
}

impl Backlog {
    fn push(&mut self, event: InputEvent) -> RfbResult<()> {
        let payload = match &event {
            InputEvent::Clipboard(text) => text.capacity(),
            _ => 0,
        };
        let bytes = payload.saturating_add(size_of::<InputEvent>());
        if bytes > QUEUE_BYTES - self.used {
            return Err(VncError::InputOverflow);
        }
        self.used += bytes;
        self.history.record(&event);
        self.events.push(event);
        Ok(())
    }

    fn motion(&mut self, point: Pointer) -> RfbResult<()> {
        let event = self.history.motion(point);
        if let Some(last @ InputEvent::Motion { .. }) = self.events.last_mut() {
            *last = event;
            return Ok(());
        }
        self.push(event)
    }

    fn delay(&self) -> Option<Duration> {
        if self.pending.is_some() || self.drained.is_some() {
            return Some(Duration::ZERO);
        }
        let events = self.events.as_slice();
        if events.is_empty() {
            return None;
        }
        if let [InputEvent::Motion { .. }] = events
            && let Some(at) = self.history.confirmed_at
        {
            return Some(GRACE.saturating_sub(at.elapsed()));
        }
        Some(Duration::ZERO)
    }

    fn retire(&mut self, bytes: usize) {
        self.used -= bytes;
        if self.used == 0
            && let Some(done) = self.drained.take()
        {
            let _ = done.send(());
        }
    }
}

enum Batch {
    Events(usize),
    Tap { packet: [u8; 16], written: usize },
    Empty,
}

#[derive(Default)]
pub(super) struct InputQueue {
    pub(super) datagram: Notify,
    pub(super) receipts: watch::Sender<[u8; UpdateCommand::BYTES]>,
    backlog: Mutex<Backlog>,
    ready: Notify,
}

impl InputQueue {
    pub(super) fn confirm(&self, edge: u64, motion: u64) {
        let mut backlog = self.backlog.lock().unwrap();
        let confirmed = backlog.history.confirm(edge, motion);
        if confirmed && matches!(backlog.events.last(), Some(InputEvent::Motion { .. })) {
            backlog.events.pop();
            backlog.retire(size_of::<InputEvent>());
        }
    }

    pub(super) fn packet(&self, buf: &mut InputPacket) -> usize {
        let mut backlog = self.backlog.lock().unwrap();
        if backlog.history.can_repeat()
            && let Some(repeat) = backlog.pending.take()
            && Instant::now() < repeat.expires
        {
            let event = InputEvent::Key(KeyStroke::Tap(repeat.key));
            if backlog.push(event).is_ok() {
                self.ready.notify_one();
            }
        }
        backlog.history.packet(buf)
    }

    fn take<W: AsyncWrite + Unpin>(
        &self,
        cx: &mut Context<'_>,
        writer: &mut W,
        batch: &mut Vec<InputEvent>,
    ) -> Poll<io::Result<Batch>> {
        let mut backlog = self.backlog.lock().unwrap();
        if !backlog.events.is_empty() {
            mem::swap(batch, &mut backlog.events);
            return Poll::Ready(Ok(Batch::Events(backlog.used)));
        }
        let Some(repeat) = &backlog.pending else {
            return Poll::Ready(Ok(Batch::Empty));
        };
        if Instant::now() >= repeat.expires {
            backlog.pending = None;
            return Poll::Ready(Ok(Batch::Empty));
        }
        let tap = KeyStroke::Tap(repeat.key);
        let mut packet = [0; 16];
        let bytes = tap.encode(&mut packet);
        let written = ready!(Pin::new(writer).poll_write(cx, bytes))?;
        if written == 0 {
            return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
        }
        backlog.pending = None;
        backlog.used += size_of::<InputEvent>();
        backlog.history.record(&InputEvent::Key(tap));
        drop(backlog);
        self.datagram.notify_one();
        Poll::Ready(Ok(Batch::Tap { packet, written }))
    }

    async fn wait(&self) {
        loop {
            let ready = self.ready.notified();
            let delay = self.backlog.lock().unwrap().delay();
            let Some(delay) = delay else {
                ready.await;
                continue;
            };
            if delay.is_zero() {
                return;
            }
            let _ = tokio::time::timeout(delay, ready).await;
        }
    }

    fn publish(
        &self,
        samples: Samples,
        events: impl IntoIterator<Item = InputEvent>,
    ) -> RfbResult<()> {
        let mut backlog = self.backlog.lock().unwrap();
        if let Some(point) = samples.motion {
            backlog.motion(point)?;
        }
        backlog.pending = samples.repeat;
        for event in events {
            backlog.pending = None;
            match event {
                InputEvent::Motion { point, .. } => backlog.motion(point)?,
                edge => backlog.push(edge)?,
            }
        }
        drop(backlog);
        self.datagram.notify_one();
        self.ready.notify_one();
        Ok(())
    }
}

pub(super) struct InputReceiver {
    pub(super) queue: Arc<InputQueue>,
    batch: Vec<InputEvent>,
}

impl InputReceiver {
    pub(super) async fn write_to<W: AsyncWrite + Unpin>(
        mut self,
        writer: Arc<tokio::sync::Mutex<BufWriter<W>>>,
        updates: Arc<impl UpdateSource>,
    ) -> RfbResult<()> {
        let mut receipts = self.queue.receipts.subscribe();
        loop {
            let packet = tokio::select! {
                biased;
                () = self.queue.wait() => None,
                request = updates.next_request() => Some(request.packet()),
                Ok(()) = receipts.changed() => Some(*receipts.borrow_and_update()),
            };
            match packet {
                Some(packet) => writer.send(&packet).await?,
                None => self.send_batch(&writer).await?,
            }
        }
    }

    async fn send_batch<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &tokio::sync::Mutex<BufWriter<W>>,
    ) -> RfbResult<()> {
        let mut writer = writer.lock().await;
        let batch = poll_fn(|cx| self.queue.take(cx, writer.get_mut(), &mut self.batch));
        let bytes = match batch.await? {
            Batch::Empty => return Ok(()),
            Batch::Tap { packet, written } => {
                writer.write_all(&packet[written..]).await?;
                size_of::<InputEvent>()
            }
            Batch::Events(bytes) => bytes,
        };
        for event in self.batch.drain(..) {
            event.write(&mut *writer).await?;
        }
        writer.flush().await?;
        drop(writer);
        self.queue.backlog.lock().unwrap().retire(bytes);
        Ok(())
    }
}
