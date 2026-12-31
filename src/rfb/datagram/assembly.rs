use std::collections::VecDeque;
use std::time::Instant;

use bytes::{Buf, BufMut};
use reed_solomon_simd::ReedSolomonDecoder;
use smallvec::SmallVec;

use super::{Order, Position, RETRY, Update};
use crate::rfb::memory::BUFFER_BYTES;
use crate::rfb::protocol::{BODY, REPORT_BYTES};
use crate::rfb::{RfbResult, VncError};

const FRAGMENT: usize = BODY - 26;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    epoch: u64,
    order: Order,
    length: usize,
    parity: usize,
    width: usize,
    count: usize,
}

impl Layout {
    fn allocation(self) -> usize {
        self.width * (self.count + self.parity)
    }

    fn read(data: &mut &[u8]) -> Option<(u64, usize, Self)> {
        if data.len() < 25 {
            return None;
        }
        let epoch = data.get_u64();
        let sequence = data.get_u64();
        if matches!(sequence, 0 | u64::MAX) {
            return None;
        }
        let order = match data.get_u8() {
            0 => Order::Sequential,
            1 => Order::Independent,
            2 => Order::Preview,
            _ => return None,
        };
        let length = data.get_u32() as usize;
        let parity = usize::from(data.get_u16());
        let index = usize::from(data.get_u16());
        let count = length.div_ceil(FRAGMENT);
        if length < 16 || parity > count + 2 || index >= count + parity {
            return None;
        }
        let width = length.div_ceil(count).next_multiple_of(2);
        if width != data.len() || count + parity > u16::MAX as usize {
            return None;
        }
        let layout = Self {
            epoch,
            order,
            length,
            parity,
            width,
            count,
        };
        Some((sequence, index, layout))
    }
}

struct Block {
    id: u64,
    layout: Layout,
    shards: Vec<u8>,
    received: SmallVec<[bool; 16]>,
    first: (usize, Instant),
    last: usize,
    updated: Instant,
    total: usize,
}

impl Block {
    fn new(id: u64, layout: Layout, mut shards: Vec<u8>) -> RfbResult<Self> {
        let now = Instant::now();
        let parts = layout.count + layout.parity;
        shards.clear();
        shards.try_reserve_exact(layout.allocation())?;
        let mut received = SmallVec::new();
        received
            .try_reserve_exact(parts)
            .map_err(|_| VncError::Fragments(parts))?;
        received.resize(parts, false);
        Ok(Self {
            id,
            layout,
            shards,
            received,
            total: 0,
            first: (0, now),
            last: 0,
            updated: now,
        })
    }

    fn storage(&self) -> usize {
        size_of::<Self>() + self.shards.capacity() + self.received.len()
    }

    fn insert(&mut self, index: usize, data: &[u8]) {
        if self.total == self.layout.count || self.received[index] {
            return;
        }
        let start = index * data.len();
        if start < self.shards.len() {
            self.shards[start..start + data.len()].copy_from_slice(data);
        } else {
            self.shards.resize(start, 0);
            self.shards.extend_from_slice(data);
        }
        self.received[index] = true;
        if self.total == 0 {
            self.first = (index, self.updated);
        } else {
            self.updated = Instant::now();
        }
        self.last = index;
        self.total += 1;
    }

    fn report(&self, mut buf: &mut [u8]) -> usize {
        if self.total == self.layout.count {
            buf.put_u64(0);
            return 8;
        }
        let ended = self.received.last() == Some(&true);
        if ended || self.updated.elapsed() >= RETRY {
            buf.put_u64(self.id);
            return 8 + self.missing(buf);
        }
        buf.put_u64(0);
        let (first, started) = self.first;
        let elapsed = self.updated - started;
        let intervals = self.last.saturating_sub(first);
        if elapsed < RETRY * 2 || self.total < 8 || intervals < self.total - 1 {
            return 8;
        }
        let spacing = elapsed / intervals as u32;
        buf.put_u64(self.id);
        buf.put_u32(spacing.as_nanos().min(u32::MAX.into()) as u32);
        REPORT_BYTES
    }

    fn missing(&self, mut buf: &mut [u8]) -> usize {
        let needed = self.layout.count - self.total;
        let limit = needed.min(buf.len() / 2);
        let original = &self.received[..self.layout.count];
        let holes = original.iter().enumerate().filter(|(_, seen)| !**seen);
        for (index, _) in holes.take(limit) {
            buf.put_u16(index as u16);
        }
        limit * 2
    }

    fn repair(
        &mut self,
        fec: &mut Option<ReedSolomonDecoder>,
    ) -> Result<(), reed_solomon_simd::Error> {
        let Layout {
            width,
            count,
            parity,
            ..
        } = self.layout;
        if !self.received[count..].contains(&true) {
            return Ok(());
        }
        let decoder = match fec {
            Some(decoder) => {
                decoder.reset(count, parity, width)?;
                decoder
            }
            None => fec.insert(ReedSolomonDecoder::new(count, parity, width)?),
        };
        for (index, shard) in self.shards.chunks_exact(width).enumerate() {
            if !self.received[index] {
                continue;
            }
            if index < count {
                decoder.add_original_shard(index, shard)?;
            } else {
                decoder.add_recovery_shard(index - count, shard)?;
            }
        }
        for (index, data) in decoder.decode()?.restored_original_iter() {
            let start = index * width;
            self.shards[start..start + width].copy_from_slice(data);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Assembly {
    blocks: VecDeque<Block>,
    memory: usize,
    spare: Vec<u8>,
    decoder: Option<ReedSolomonDecoder>,
    epoch: u64,
    delivered: u64,
    submitted: u64,
    pub(super) latest: u64,
    pub(super) broken: bool,
}

impl Assembly {
    pub(super) fn receive(&mut self, mut data: &[u8]) -> RfbResult<()> {
        let Some((id, index, layout)) = Layout::read(&mut data) else {
            return Ok(());
        };
        if layout.epoch < self.epoch || id <= self.delivered {
            return Ok(());
        }
        match layout.order {
            Order::Independent if self.broken || id > self.delivered + 1 => {
                let before = self.blocks.partition_point(|block| block.id < id);
                for old in self.blocks.drain(..before) {
                    self.memory -= old.storage();
                }
                self.delivered = id - 1;
                self.broken = false;
            }
            _ if self.broken => return Ok(()),
            _ => {}
        }
        self.latest = self.latest.max(id);
        let at = self.position(id, layout).inspect_err(|error| {
            tracing::error!(epoch = layout.epoch, id, index, %error, "UDP assembly");
        })?;
        let block = &mut self.blocks[at];
        if block.layout == layout {
            block.insert(index, data);
        }
        Ok(())
    }

    fn position(&mut self, id: u64, layout: Layout) -> RfbResult<usize> {
        let slot = self.blocks.binary_search_by_key(&id, |block| block.id);
        let at = match slot {
            Ok(at) => return Ok(at),
            Err(at) => at,
        };
        let payload = layout.allocation();
        let metadata = size_of::<Block>() + layout.count + layout.parity;
        let room = BUFFER_BYTES.saturating_sub(self.memory + metadata);
        if payload > room {
            return Err(VncError::Assembly {
                used: self.memory,
                payload,
                room,
            });
        }
        let spare = std::mem::take(&mut self.spare);
        let shards = if spare.capacity() <= room {
            spare
        } else {
            Vec::new()
        };
        self.blocks.try_reserve(1)?;
        let block = Block::new(id, layout, shards)?;
        self.memory += block.storage();
        self.blocks.insert(at, block);
        Ok(at)
    }

    pub(super) fn advance(&mut self, position: Position) {
        self.epoch = position.epoch;
        self.delivered = self.delivered.max(position.decoded);
        self.submitted = position.decoded;
        self.blocks.retain(|block| {
            let keep = block.layout.epoch >= self.epoch && block.id > self.delivered;
            if !keep {
                self.memory -= block.storage();
            }
            keep
        });
        self.latest = self.blocks.back().map_or(0, |b| b.id);
        self.broken = false;
    }

    pub(super) fn reset(&mut self) {
        for block in self.blocks.drain(..) {
            self.memory -= block.storage();
        }
        self.delivered = self.delivered.max(self.latest);
        self.submitted = 0;
        self.broken = true;
    }

    fn ready(&self) -> Option<usize> {
        let wanted = self.delivered + 1;
        self.blocks.iter().position(|block| {
            let layout = block.layout;
            if layout.epoch != self.epoch || block.total < layout.count {
                return false;
            }
            block.id == wanted || layout.order == Order::Preview
        })
    }

    fn extract(&mut self, at: usize) -> Result<Update, reed_solomon_simd::Error> {
        let block = &mut self.blocks[at];
        let layout = block.layout;
        if layout.order != Order::Delivered {
            block.repair(&mut self.decoder)?;
        }
        let mut update = Update {
            sequence: block.id,
            received: block.updated,
            span: block.updated - block.first.1,
            epoch: layout.epoch,
            order: layout.order,
            data: std::mem::take(&mut block.shards),
        };
        update.data.truncate(layout.length);
        if block.id != self.delivered + 1 {
            block.layout.order = Order::Delivered;
            return Ok(update);
        }
        if layout.order == Order::Preview {
            update.order = Order::Sequential;
        }
        self.delivered = block.id;
        self.submitted = block.id;
        self.memory -= block.storage();
        self.blocks.pop_front();
        Ok(update)
    }

    pub(super) fn release(&mut self, updates: &tokio::sync::mpsc::Sender<Update>) {
        while let Some(at) = self.ready() {
            let Ok(slot) = updates.try_reserve() else {
                return;
            };
            match self.extract(at) {
                Ok(update) => slot.send(update),
                Err(error) => {
                    let block = &self.blocks[at];
                    let sequence = block.id;
                    let epoch = block.layout.epoch;
                    tracing::warn!(epoch, sequence, %error, "UDP fragment recovery");
                    self.reset();
                    return;
                }
            }
        }
    }

    pub(super) fn recycle(&mut self, update: Update) {
        let bytes = update.data.capacity();
        self.memory -= bytes;
        if bytes > self.spare.capacity() && bytes <= BUFFER_BYTES - self.memory {
            self.spare = update.data;
        }
    }

    pub(super) fn report(&self, decoded: u64, mut buf: &mut [u8]) -> usize {
        if self.broken {
            buf.put_u64(u64::MAX);
            buf.put_u64(self.delivered);
            return 16;
        }
        if self.submitted > decoded {
            buf.put_u64(0);
            buf.put_u64(self.submitted);
            buf.put_u32(0);
            return REPORT_BYTES;
        }
        let wanted = self.delivered + 1;
        if let Some(first) = self.blocks.front().filter(|b| b.id == wanted) {
            return first.report(buf);
        }
        buf.put_u64(if self.latest >= wanted { wanted } else { 0 });
        8
    }
}
