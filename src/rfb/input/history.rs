use bytes::BufMut;
use std::collections::VecDeque;
use std::time::Instant;

use super::{GRACE, InputEvent, Pointer};
use crate::rfb::protocol::{EDGE_LIMIT, InputPacket};

#[derive(Default)]
pub(super) struct History {
    edges: VecDeque<[u8; 8]>,
    end: u64,
    motion: u64,
    position: Option<Pointer>,
    pub(super) confirmed_at: Option<Instant>,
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

    pub(super) fn can_repeat(&self) -> bool {
        let pending = self.end - self.acknowledged;
        let complete = pending == self.edges.len() as u64;
        let room = self.edges.len() + 2 <= EDGE_LIMIT / 2;
        complete && room && self.confirmed_at.is_some_and(|at| at.elapsed() < GRACE)
    }

    pub(super) fn record(&mut self, event: &InputEvent) {
        match event {
            InputEvent::Motion { .. } => {}
            InputEvent::Buttons(point) => {
                self.position = None;
                self.append(point.packet());
            }
            InputEvent::Key(stroke) => {
                let mut bytes = [0; 16];
                let packets = stroke.encode(&mut bytes).as_chunks::<8>().0;
                packets.iter().for_each(|&packet| self.append(packet));
            }
            InputEvent::Clipboard(_) => {
                self.end += 1;
                self.edges.clear();
                self.position = None;
            }
        }
    }

    pub(super) fn motion(&mut self, point: Pointer) -> InputEvent {
        let serial = self.confirmed_at.map(|_| {
            self.motion += 1;
            self.position = Some(point);
            self.motion
        });
        InputEvent::Motion { point, serial }
    }

    pub(super) fn confirm(&mut self, edge: u64, motion: u64) -> bool {
        if edge > self.end || edge < self.acknowledged || motion > self.motion {
            return false;
        }
        let progress = edge > self.acknowledged;
        self.acknowledged = edge;
        let keep = (self.end - edge) as usize;
        let count = self.edges.len().saturating_sub(keep);
        self.edges.drain(..count);
        if self.motion > motion {
            return false;
        }
        if progress || self.edges.is_empty() || self.position.is_some() {
            self.confirmed_at = Some(Instant::now());
        }
        self.position.take().is_some()
    }

    pub(super) fn packet(&self, packet: &mut InputPacket) -> usize {
        if self.edges.is_empty() && self.position.is_none() {
            return 0;
        }
        let mut buf = packet.as_mut_slice();
        let capacity = buf.len();
        buf.put_u64(self.end);
        if let Some(point) = self.position {
            buf.put_u64(self.motion);
            buf.put_u16(point.x);
            buf.put_u16(point.y);
        } else {
            buf.put_bytes(0, 12);
        }
        let (head, tail) = self.edges.as_slices();
        buf.put_slice(head.as_flattened());
        buf.put_slice(tail.as_flattened());
        capacity - buf.len()
    }
}
