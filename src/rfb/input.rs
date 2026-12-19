use bytes::BufMut;
use std::collections::VecDeque;
use std::mem;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, oneshot, watch};

use super::VncError;
use super::events::{InputEvent, KeyStroke, Pointer, PointerInput};
use super::memory::TEXT_BYTES;
use super::protocol::{PacketSink, UpdateCommand};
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
    fn push(&mut self, event: InputEvent) -> Result<(), VncError> {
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

    fn motion(&mut self, point: Pointer) -> Result<(), VncError> {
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
    Wait,
    Pending(Instant),
    Send(usize),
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
        let backlog = self.backlog.lock().unwrap();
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

    fn take(&self, batch: &mut Vec<InputEvent>) -> Batch {
        let mut backlog = self.backlog.lock().unwrap();
        let sample = backlog
            .pending
            .take()
            .filter(|r| Instant::now() < r.expires);
        if let Some(sample) = sample {
            let event = InputEvent::Key(KeyStroke::Tap(sample.key));
            if backlog.push(event).is_ok() {
                self.datagram.notify_one();
            }
        }
        if backlog.events.is_empty() {
            return Batch::Wait;
        }
        let replaceable = matches!(backlog.events.as_slice(), [InputEvent::Motion { .. }]);
        let deadline = backlog.history.confirmed_at.map(|at| at + GRACE);
        if replaceable
            && let Some(due) = deadline
            && due > Instant::now()
        {
            return Batch::Pending(due);
        }
        mem::swap(batch, &mut backlog.events);
        Batch::Send(backlog.used)
    }

    fn publish(&self, samples: Samples, ordered: Option<InputEvent>) -> Result<(), VncError> {
        let mut backlog = self.backlog.lock().unwrap();
        let reliable = ordered.is_some();
        let wake = backlog.events.is_empty() || reliable || samples.repeat.is_some();
        let mut immediate = samples.motion.is_some() || reliable;
        if immediate {
            backlog.pending = None;
        }
        if let Some(pointer) = samples.motion {
            backlog.motion(pointer)?;
        }
        if let Some(event) = ordered {
            backlog.push(event)?;
        } else if let Some(repeat) = samples.repeat.filter(|r| Instant::now() < r.expires) {
            if backlog.history.can_repeat() {
                backlog.pending = None;
                backlog.push(InputEvent::Key(KeyStroke::Tap(repeat.key)))?;
                immediate = true;
            } else {
                backlog.pending = Some(repeat);
            }
        }
        let notify = wake && (!backlog.events.is_empty() || backlog.pending.is_some());
        drop(backlog);
        if immediate {
            self.datagram.notify_one();
        }
        if notify {
            self.ready.notify_one();
        }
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
            _ => self.publish(Some(InputEvent::Key(stroke))),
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
        if self.samples.motion.is_some() || self.samples.repeat.is_some() {
            self.publish(None);
        }
    }

    pub(crate) fn copy_text(&mut self, text: Arc<String>) {
        if text.len() > TEXT_BYTES {
            self.close_on_overflow();
            return;
        }
        self.publish(Some(InputEvent::Clipboard(text)));
    }

    fn publish(&mut self, ordered: Option<InputEvent>) {
        let samples = mem::take(&mut self.samples);
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        if queue.publish(samples, ordered).is_err() {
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
            self.publish(Some(InputEvent::Buttons(pointer)));
        }
    }
}

impl InputReceiver {
    pub(super) async fn write_to<W: AsyncWrite + Unpin>(
        mut self,
        writer: Arc<tokio::sync::Mutex<W>>,
        updates: Arc<impl UpdateSource>,
    ) -> Result<(), VncError> {
        let mut receipts = self.queue.receipts.subscribe();
        loop {
            tokio::select! {
                biased;
                bytes = self.next_batch() => self.send_batch(&writer, bytes).await?,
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
        writer: &tokio::sync::Mutex<W>,
        bytes: usize,
    ) -> Result<(), VncError> {
        let mut writer = writer.lock().await;
        for event in self.batch.drain(..) {
            event.write(&mut *writer).await?;
        }
        writer.flush().await?;
        drop(writer);
        self.queue.backlog.lock().unwrap().used -= bytes;
        Ok(())
    }

    async fn next_batch(&mut self) -> usize {
        loop {
            let notify = self.queue.ready.notified();
            let batch = self.queue.take(&mut self.batch);
            if let Batch::Send(bytes) = batch {
                return bytes;
            }
            if let Batch::Pending(due) = batch {
                let _ = tokio::time::timeout_at(due.into(), notify).await;
            } else {
                notify.await;
            }
        }
    }
}
