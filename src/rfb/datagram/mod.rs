mod assembly;

use std::io::{self, Result};
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut};
use snow::{Builder, StatelessTransportState};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

use self::assembly::Assembly;
use super::input::{HISTORY_HEADER, InputQueue};
use super::protocol::{PacketSink, UpdateCommand};
use super::{RfbResult, VncError};

const NOISE: &str = "Noise_NN_25519_ChaChaPoly_SHA256";
const MTU: usize = 1200;
const BODY: usize = MTU - 32;
const STATUS_BYTES: usize = 28;
pub(super) const INPUT_BYTES: usize = BODY - STATUS_BYTES - 20;
const RETRY: Duration = Duration::from_millis(20);
const INPUT_RETRY: Duration = Duration::from_millis(5);
const HEARTBEAT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Order {
    Sequential,
    Independent,
    Preview,
    Delivered,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Position {
    pub epoch: u64,
    pub decoded: u64,
}

impl Position {
    pub fn replay(self, epoch: u64, first: u64, count: u16) -> RfbResult<Range<u64>> {
        if epoch != self.epoch || first == 0 || count == 0 {
            return Err(VncError::InvalidImageData);
        }
        let end = first
            .checked_add(u64::from(count))
            .ok_or(VncError::ResourceLimit)?;
        if first > self.decoded + 1 || end <= self.decoded {
            return Err(VncError::InvalidImageData);
        }
        Ok(first..end)
    }
}

pub(super) struct Update {
    pub sequence: u64,
    pub epoch: u64,
    pub order: Order,
    pub data: Vec<u8>,
    received: Instant,
    span: Duration,
}

pub(super) enum Receipt {
    Fence(u64),
    Frame(Update, Position),
    Reset,
    Desktop(Position),
}

pub(super) enum Channel {
    Pending {
        remote: SocketAddr,
        inputs: Arc<InputQueue>,
    },
    Connected {
        updates: mpsc::Receiver<Update>,
        receipts: mpsc::Sender<Receipt>,
        _task: AbortOnDropHandle<()>,
    },
}

impl Channel {
    pub async fn receive(&mut self) -> Option<Update> {
        match self {
            Self::Pending { .. } => std::future::pending().await,
            Self::Connected { updates, .. } => updates.recv().await,
        }
    }

    pub async fn open(&mut self, offer: &[u8], writer: &impl PacketSink) -> Result<()> {
        let Self::Pending { remote, inputs } = self else {
            return Err(io::Error::other("duplicate datagram offer"));
        };
        let mut response = [0; 49];
        response[0] = 250;
        let link = match Link::connect(*remote, offer, &mut response[1..]).await {
            Ok(link) => link,
            Err(error) => {
                tracing::debug!("Datagram negotiation failed: {error}");
                return Ok(());
            }
        };
        writer.send(&response).await?;
        let (tx, updates) = mpsc::channel(4);
        let (receipts, rx) = mpsc::channel(16);
        let task = link.run(inputs.clone(), tx, rx);
        *self = Self::Connected {
            updates,
            receipts,
            _task: AbortOnDropHandle::new(tokio::spawn(task)),
        };
        Ok(())
    }

    pub async fn receipt(&self, receipt: Receipt) {
        if let Self::Connected { receipts, .. } = self {
            let _ = receipts.send(receipt).await;
        }
    }
}

#[derive(Default)]
struct Window {
    highest: u64,
    seen: u128,
}

impl Window {
    fn accept(&mut self, nonce: u64) -> bool {
        if nonce > self.highest {
            let delta = nonce - self.highest;
            self.seen = if delta < u128::BITS.into() {
                self.seen << delta
            } else {
                0
            };
            self.highest = nonce;
        }
        let distance = self.highest - nonce;
        if distance >= u128::BITS.into() {
            return false;
        }
        let bit = 1 << distance;
        if self.seen & bit != 0 {
            return false;
        }
        self.seen |= bit;
        true
    }

    fn loss(&self) -> u8 {
        let span = self.highest.saturating_add(1).min(u128::BITS.into()) as u32;
        let recent = (span / 4).min(8);
        let count = span - recent;
        let lost = count.saturating_sub((self.seen >> recent).count_ones());
        (lost * 255 / count) as u8
    }
}

enum Path {
    Searching,
    Probing([u8; 8]),
    Active([u8; 8]),
}

struct Link {
    socket: UdpSocket,
    cipher: StatelessTransportState,
    id: u64,
    nonce: u64,
    window: Window,
    frames: Assembly,
    decoded: u64,
    received_at: Instant,
    span: Duration,
    fence: u64,
    path: Path,
    heartbeat: Instant,
    retry: Option<Instant>,
    repeat: u8,
}

impl Link {
    async fn connect(remote: SocketAddr, offer: &[u8], reply: &mut [u8]) -> Result<Self> {
        let bind = if remote.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(remote).await?;
        let params = NOISE.parse().map_err(io::Error::other)?;
        let mut state = Builder::new(params)
            .build_responder()
            .map_err(io::Error::other)?;
        state
            .read_message(offer, &mut [])
            .map_err(io::Error::other)?;
        state.write_message(&[], reply).map_err(io::Error::other)?;
        let id = u64::from_be_bytes(state.get_handshake_hash()[..8].try_into().unwrap());
        let cipher = state
            .into_stateless_transport_mode()
            .map_err(io::Error::other)?;
        Ok(Self {
            socket,
            cipher,
            id,
            nonce: 0,
            window: Window::default(),
            frames: Assembly::default(),
            decoded: 0,
            received_at: Instant::now(),
            span: Duration::ZERO,
            fence: 0,
            path: Path::Searching,
            heartbeat: Instant::now(),
            retry: None,
            repeat: 0,
        })
    }

    async fn run(
        mut self,
        inputs: Arc<InputQueue>,
        updates: mpsc::Sender<Update>,
        mut receipts: mpsc::Receiver<Receipt>,
    ) {
        let mut packet = [0; MTU + 1];
        let mut tick = Instant::now();
        loop {
            let due = if self.retry.is_some() || self.needs_report() {
                tick.min(self.heartbeat)
            } else {
                self.heartbeat
            };
            let incoming = self.socket.recv(&mut packet);
            tokio::select! {
                biased;
                _ = inputs.datagram.notified() => tick = self.input(&inputs),
                Some(ack) = receipts.recv() => self.receipt(ack, &inputs, &mut tick),
                _ = tokio::time::sleep_until(due.into()) => tick = self.tick(&inputs),
                Ok(n @ 33..=MTU) = incoming => self.receive(&packet[..n], &inputs),
            }
            self.frames.release(&updates);
        }
    }

    fn input(&mut self, inputs: &InputQueue) -> Instant {
        let now = Instant::now();
        self.retry = self.report(inputs).then_some(now);
        now + INPUT_RETRY
    }

    fn needs_report(&self) -> bool {
        self.frames.broken || self.decoded < self.frames.latest || self.repeat > 0
    }

    fn tick(&mut self, inputs: &InputQueue) -> Instant {
        let now = Instant::now();
        let pending = self.retry.filter(|start| start.elapsed() < HEARTBEAT);
        let sending = pending.is_some() || self.needs_report();
        let active = sending && matches!(self.path, Path::Active(_));
        let probe = active && now + HEARTBEAT >= self.heartbeat + RETRY * 5;
        if now >= self.heartbeat || probe {
            self.hello();
        }
        self.retry = if sending && self.report(inputs) {
            pending
        } else {
            None
        };
        self.repeat = self.repeat.saturating_sub(1);
        let elapsed = self.retry.map_or(RETRY, |start| now - start);
        now + elapsed.clamp(INPUT_RETRY, RETRY)
    }

    fn send(&mut self, data: &[u8]) {
        let mut packet = [0; MTU];
        let mut header = &mut packet[..16];
        header.put_u64(self.id);
        header.put_u64(self.nonce);
        let Ok(n) = self
            .cipher
            .write_message(self.nonce, data, &mut packet[16..])
        else {
            return;
        };
        self.nonce += 1;
        let _ = self.socket.try_send(&packet[..16 + n]);
    }

    fn hello(&mut self) {
        let mut hello = [0; 9];
        let (token, interval) = match self.path {
            Path::Searching => ([0; 8], RETRY * 6),
            Path::Probing(token) => (token, RETRY * 3),
            Path::Active(token) => (token, HEARTBEAT),
        };
        hello[1..].copy_from_slice(&token);
        self.send(&hello);
        self.heartbeat = Instant::now() + interval;
    }

    fn receive(&mut self, mut packet: &[u8], inputs: &InputQueue) {
        if packet.get_u64() != self.id {
            return;
        }
        let nonce = packet.get_u64();
        let mut buf = [0; BODY];
        let Ok(n) = self.cipher.read_message(nonce, packet, &mut buf) else {
            return;
        };
        if n == 0 || !self.window.accept(nonce) {
            return;
        }
        let data = &buf[1..n];
        match buf[0] {
            0 if data.len() == 8 && nonce == self.window.highest => {
                self.path = Path::Probing(data.try_into().unwrap());
                self.hello();
            }
            1 if data.len() == 24 => self.confirm(data, inputs),
            2 => self.frames.receive(data),
            _ => {}
        }
    }

    fn confirm(&mut self, mut data: &[u8], inputs: &InputQueue) {
        inputs.confirm(data.get_u64(), data.get_u64());
        self.frames.latest = self.frames.latest.max(data.get_u64());
        if let Path::Probing(token) = self.path {
            self.path = Path::Active(token);
            self.heartbeat = Instant::now() + HEARTBEAT;
            self.report(inputs);
        }
    }

    fn receipt(&mut self, receipt: Receipt, inputs: &InputQueue, tick: &mut Instant) {
        if self.retry.is_none() {
            *tick = Instant::now() + RETRY;
        }
        let sequence = match receipt {
            Receipt::Frame(update, position) => {
                let advanced = position.decoded > self.decoded;
                if advanced {
                    self.decoded = position.decoded;
                    self.received_at = update.received;
                    self.span = update.span;
                    self.repeat = 2;
                }
                self.frames.recycle(update);
                advanced.then_some(self.decoded)
            }
            Receipt::Desktop(position) => {
                self.frames.advance(position);
                self.decoded = position.decoded;
                self.repeat = 0;
                return;
            }
            Receipt::Fence(end) => {
                self.fence = end;
                self.repeat = 8;
                None
            }
            Receipt::Reset => {
                self.frames.reset();
                None
            }
        };
        self.report(inputs);
        if let Some(sequence) = sequence {
            let receipt = UpdateCommand::Receipt {
                sequence,
                loss: self.window.loss(),
            };
            inputs.receipts.send_replace(receipt.packet());
        }
    }

    fn report(&mut self, inputs: &InputQueue) -> bool {
        if matches!(self.path, Path::Searching) {
            return false;
        }
        let mut packet = [0; BODY];
        let (header, payload) = packet.split_at_mut(STATUS_BYTES);
        let n = inputs.packet(&mut payload[..INPUT_BYTES]);
        if n == 0 && !self.needs_report() {
            return false;
        }
        let delay = self.received_at.elapsed().as_micros().min(u32::MAX.into());
        let mut out = header;
        out.put_u8(1);
        out.put_u64(self.decoded);
        out.put_u32(delay as u32);
        out.put_u32(self.span.as_micros().min(u32::MAX.into()) as u32);
        out.put_u64(self.fence);
        let loss = self.window.loss();
        out.put_u8(loss);
        out.put_u16(n as u16);
        let report = self.frames.report(&mut payload[n..]);
        let size = STATUS_BYTES + n + report;
        let data = &packet[..size];
        self.send(data);
        let first_edge = n > HISTORY_HEADER && self.retry.is_none();
        if first_edge && loss > u8::MAX / 20 {
            self.send(data);
        }
        n != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_requires_a_contiguous_suffix_in_the_current_epoch() {
        let position = Position {
            epoch: 3,
            decoded: 8,
        };
        let pending = position.replay(3, 6, 5).unwrap();
        let decoded = position.decoded;
        let suffix: Vec<_> = pending.filter(|&id| id > decoded).collect();
        assert_eq!(suffix, [9, 10]);
        assert_eq!(position.replay(3, 9, 1).unwrap(), 9..10);
        assert_eq!(position.replay(3, 8, 1).unwrap(), 8..9);
        let invalid = [
            (2, 8, 2),
            (3, 10, 1),
            (3, 0, 3),
            (3, 7, 0),
            (3, u64::MAX, 1),
        ];
        for (epoch, first, count) in invalid {
            assert!(position.replay(epoch, first, count).is_err());
        }
    }
}
