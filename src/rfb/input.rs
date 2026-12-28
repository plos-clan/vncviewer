use bytes::BufMut;
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{Notify, oneshot, watch};

use super::events::{InputEvent, KeyStroke, Pointer, PointerInput};
use super::memory::TEXT_BYTES;
use super::protocol::{PacketSink, UpdateCommand};
use super::{RfbResult, VncError};
use xkeysym::Keysym;

const INPUT_BYTES: usize = TEXT_BYTES * 2;
const GRACE: Duration = Duration::from_millis(120);
const EDGE_LIMIT: usize = (super::datagram::INPUT_BYTES - HISTORY_HEADER) / 8;
pub(super) const HISTORY_HEADER: usize = 8 + 8 + 2 + 2;

pub(super) trait UpdateSource {
    async fn next_request(&self) -> UpdateCommand;
}

pub(crate) struct Input {
    queue: Weak<InputQueue>,
    overflow: Option<oneshot::Sender<()>>,
    samples: Samples,
    pointer: Option<Pointer>,
    deferred: Option<SmallVec<[InputEvent; 4]>>,
}

#[derive(Default)]
struct Samples {
    motion: Option<Pointer>,
    repeat: Option<Repeat>,
}

struct Repeat {
    key: Keysym,
    expires: Instant,
}

pub(super) struct InputReceiver {
    pub queue: Arc<InputQueue>,
    batch: Vec<InputEvent>,
}

#[derive(Default)]
pub(super) struct InputQueue {
    pub datagram: Notify,
    pub receipts: watch::Sender<[u8; UpdateCommand::BYTES]>,
    backlog: Mutex<Backlog>,
    ready: Notify,
}

#[derive(Default)]
struct Backlog {
    history: History,
    events: Vec<InputEvent>,
    used: usize,
    pending: Option<Repeat>,
}

#[derive(Default)]
struct History {
    edges: VecDeque<[u8; 8]>,
    end: u64,
    motion: u64,
    position: Option<Pointer>,
    confirmed_at: Option<Instant>,
    acknowledged: u64,
}

impl History {
    fn append(&mut self, packet: [u8; 8]) {
        if self.edges.len() == EDGE_LIMIT {
            self.edges.pop_front();
        }
        self.edges.push_back(packet);
        self.end += 1;
    }

    fn key(&mut self, stroke: KeyStroke) {
        let mut bytes = [0; 16];
        for &packet in stroke.encode(&mut bytes).as_chunks::<8>().0 {
            self.append(packet);
        }
    }

    fn can_repeat(&self) -> bool {
        let pending = self.end - self.acknowledged;
        let complete = pending == self.edges.len() as u64;
        let room = self.edges.len() + 2 <= EDGE_LIMIT / 2;
        complete && room && self.confirmed_at.is_some_and(|at| at.elapsed() < GRACE)
    }

    fn record(&mut self, event: &InputEvent) {
        match event {
            InputEvent::Motion { .. } => {}
            InputEvent::Buttons(point) => {
                self.position = None;
                self.append(point.packet());
            }
            InputEvent::Key(stroke) => self.key(*stroke),
            InputEvent::Clipboard(_) => {
                self.end += 1;
                self.edges.clear();
                self.position = None;
            }
        }
    }
}

impl Backlog {
    fn push(&mut self, event: InputEvent) -> RfbResult<()> {
        let payload = match &event {
            InputEvent::Clipboard(text) => text.capacity(),
            _ => 0,
        };
        let bytes = payload.saturating_add(size_of::<InputEvent>());
        if bytes > INPUT_BYTES - self.used {
            return Err(VncError::InputOverflow);
        }
        self.used += bytes;
        self.history.record(&event);
        self.events.push(event);
        Ok(())
    }

    fn motion(&mut self, point: Pointer) -> RfbResult<()> {
        let history = &mut self.history;
        let serial = history.confirmed_at.map(|_| {
            history.motion += 1;
            history.position = Some(point);
            history.motion
        });
        let event = InputEvent::Motion { point, serial };
        if let Some(last @ InputEvent::Motion { .. }) = self.events.last_mut() {
            *last = event;
            return Ok(());
        }
        self.push(event)
    }
}

enum Batch {
    Events(usize),
    Tap { packet: [u8; 16], written: usize },
    Empty,
}

impl InputQueue {
    pub fn confirm(&self, edge: u64, motion: u64) {
        let mut backlog = self.backlog.lock().unwrap();
        let history = &mut backlog.history;
        if edge > history.end || edge < history.acknowledged || motion > history.motion {
            return;
        }
        let progress = edge > history.acknowledged;
        history.acknowledged = edge;
        let keep = (history.end - edge) as usize;
        let count = history.edges.len().saturating_sub(keep);
        history.edges.drain(..count);
        if history.motion > motion {
            return;
        }
        if progress || history.edges.is_empty() || history.position.is_some() {
            history.confirmed_at = Some(Instant::now());
        }
        if history.position.is_none() {
            return;
        }
        history.position = None;
        if matches!(backlog.events.last(), Some(InputEvent::Motion { .. })) {
            backlog.events.pop();
            backlog.used -= size_of::<InputEvent>();
        }
    }

    pub fn packet(&self, mut buf: &mut [u8]) -> usize {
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
        let history = &backlog.history;
        if history.edges.is_empty() && history.position.is_none() {
            return 0;
        }
        let capacity = buf.len();
        buf.put_u64(history.end);
        if let Some(point) = history.position {
            buf.put_u64(history.motion);
            buf.put_u16(point.x);
            buf.put_u16(point.y);
        } else {
            buf.put_bytes(0, 12);
        }
        let (head, tail) = history.edges.as_slices();
        buf.put_slice(head.as_flattened());
        buf.put_slice(tail.as_flattened());
        capacity - buf.len()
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
        backlog.history.record(&InputEvent::Key(tap));
        drop(backlog);
        self.datagram.notify_one();
        Poll::Ready(Ok(Batch::Tap { packet, written }))
    }

    async fn wait(&self) {
        loop {
            let ready = self.ready.notified();
            let due = {
                let backlog = self.backlog.lock().unwrap();
                if backlog.pending.is_some() {
                    return;
                }
                let events = backlog.events.as_slice();
                match (events, backlog.history.confirmed_at) {
                    ([], _) => None,
                    ([InputEvent::Motion { .. }], Some(at)) => Some(at),
                    _ => return,
                }
            };
            let Some(at) = due else {
                ready.await;
                continue;
            };
            let deadline = at + GRACE;
            if Instant::now() >= deadline {
                return;
            }
            let _ = tokio::time::timeout_at(deadline.into(), ready).await;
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
        match stroke {
            KeyStroke::Repeat(key) => {
                self.samples.repeat = Some(Repeat {
                    key,
                    expires: Instant::now() + GRACE,
                });
            }
            _ => self.publish(InputEvent::Key(stroke)),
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

    fn publish(&mut self, event: InputEvent) {
        let samples = mem::take(&mut self.samples);
        let Some(deferred) = &mut self.deferred else {
            return self.send(samples, [event]);
        };
        if size_of_val(deferred.as_slice()) >= INPUT_BYTES {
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

impl InputReceiver {
    pub(super) async fn write_to<W: AsyncWrite + Unpin>(
        mut self,
        writer: Arc<tokio::sync::Mutex<BufWriter<W>>>,
        updates: Arc<impl UpdateSource>,
    ) -> RfbResult<()> {
        let mut receipts = self.queue.receipts.subscribe();
        loop {
            tokio::select! {
                biased;
                () = self.queue.wait() => self.send_batch(&writer).await?,
                request = updates.next_request() => writer.send(&request.packet()).await?,
                Ok(()) = receipts.changed() => {
                    let packet = *receipts.borrow_and_update();
                    writer.send(&packet).await?;
                }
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
                0
            }
            Batch::Events(bytes) => {
                for event in self.batch.drain(..) {
                    event.write(&mut *writer).await?;
                }
                bytes
            }
        };
        writer.flush().await?;
        drop(writer);
        if bytes > 0 {
            self.queue.backlog.lock().unwrap().used -= bytes;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_waits_for_text_on_both_transports() {
        let (mut input, receiver) = Input::channel(oneshot::channel().0);
        input.defer();
        input.key(KeyStroke::Tap(Keysym::v));
        let point = Pointer {
            x: 12,
            y: 43,
            buttons: 1,
        };
        input.set_pointer(point);
        input.key(KeyStroke::Up(Keysym::Control_L));
        let queue = &receiver.queue;
        assert_eq!(queue.packet(&mut [0; 128]), 0);
        assert!(queue.backlog.lock().unwrap().events.is_empty());
        let text = Arc::new(String::from("pasted"));
        input.resume(Some(text.clone()));
        let expected = [
            InputEvent::Clipboard(text),
            InputEvent::Key(KeyStroke::Tap(Keysym::v)),
            InputEvent::Buttons(point),
            InputEvent::Key(KeyStroke::Up(Keysym::Control_L)),
        ];
        let backlog = queue.backlog.lock().unwrap();
        assert_eq!(backlog.events, expected);
        assert_eq!(backlog.history.end, 5);
        assert_eq!(backlog.history.edges.len(), 4);
    }

    #[test]
    fn cancelled_read_releases_input_without_stale_repeats() {
        let (mut input, receiver) = Input::channel(oneshot::channel().0);
        input.defer();
        input.key(KeyStroke::Tap(Keysym::v));
        input.key(KeyStroke::Repeat(Keysym::v));
        input.flush_samples();
        input.cancel_repeat(Keysym::v);
        input.resume(None);
        input.flush_samples();
        input.key(KeyStroke::Up(Keysym::Control_L));
        let expected = [
            InputEvent::Key(KeyStroke::Tap(Keysym::v)),
            InputEvent::Key(KeyStroke::Up(Keysym::Control_L)),
        ];
        let backlog = receiver.queue.backlog.lock().unwrap();
        assert_eq!(backlog.events, expected);
        assert!(backlog.pending.is_none());
    }
}
