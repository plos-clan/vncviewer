use std::sync::Arc;

use bytemuck::allocation::try_zeroed_vec;
use smallvec::SmallVec;

use super::memory::BUFFER_BYTES;
use super::protocol::Page;
use super::{RfbResult, VncError};
use crate::frame::{Damage, Frame, ImageSize, Pixel, Raster, Rect};

type Pixels = Arc<Vec<Pixel>>;

#[derive(Default)]
struct Storage {
    current: Option<Pixels>,
    spare: Option<Pixels>,
    stale: Damage<Rect>,
}

impl Storage {
    fn acquire(&mut self, size: ImageSize) -> RfbResult<Pixels> {
        if let Some(mut buffer) = self.spare.take()
            && Arc::get_mut(&mut buffer).is_some()
        {
            return Ok(buffer);
        }
        let buffer = try_zeroed_vec(size.area()).map_err(|_| VncError::ResourceLimit)?;
        self.stale = Damage::from(Rect::from(size));
        Ok(Arc::new(buffer))
    }

    fn prepare(&mut self, size: ImageSize, covered: Rect) -> RfbResult<Pixels> {
        let mut target = self.acquire(size)?;
        let Some(source) = &self.current else {
            return Ok(target);
        };
        let pixels = Arc::get_mut(&mut target).unwrap();
        let mut raster = Raster { size, pixels };
        for &rect in &self.stale.regions {
            raster.restore(rect, source, covered);
        }
        Ok(target)
    }

    fn commit(&mut self, size: ImageSize, pixels: Pixels, damage: Damage<Rect>) -> Frame {
        self.spare = self.current.replace(pixels.clone());
        self.stale = damage.clone();
        Frame {
            size,
            pixels,
            damage,
        }
    }
}

#[derive(Default)]
enum Pending {
    #[default]
    Patches,
    Replacement(Pixels),
    Overlay(Rect),
}

enum Paint {
    Bitmap(usize),
    Solid(Pixel),
    Copy(Rect),
}

struct Change {
    rect: Rect,
    paint: Paint,
}

impl Change {
    fn apply(self, target: &mut Raster<'_>, data: &[Pixel], prior: Option<&[Pixel]>) {
        match (self.paint, prior) {
            (Paint::Bitmap(at), _) => {
                let [width, _] = self.rect.size.dimensions();
                target.write(self.rect, &data[at..], width);
            }
            (Paint::Solid(color), _) => target.fill(self.rect, color),
            (Paint::Copy(source), None) => target.copy(source, self.rect),
            (Paint::Copy(source), Some(previous)) => {
                let stride = target.size.dimensions()[0];
                let start = source.offset(stride);
                target.write(self.rect, &previous[start..], stride);
            }
        }
    }
}

#[derive(Default)]
struct Patches {
    changes: SmallVec<[Change; 4]>,
    buffer: Vec<Pixel>,
    used: usize,
}

impl Patches {
    fn clear(&mut self) {
        self.changes.clear();
        self.used = 0;
    }

    fn discard_covered(&mut self, rect: Rect) {
        while let Some(last) = self.changes.last() {
            if !rect.covers(last.rect) {
                break;
            }
            if let Paint::Bitmap(offset) = last.paint {
                self.used = offset;
            }
            self.changes.pop();
        }
    }

    fn allocate(&mut self, size: ImageSize, area: usize) -> RfbResult<Raster<'_>> {
        let offset = self.used;
        let end = offset + size.area();
        let limit = BUFFER_BYTES / size_of::<Pixel>();
        if end > limit {
            return Err(VncError::ResourceLimit);
        }
        if end > self.buffer.len() {
            let capacity = end.next_power_of_two().min(area).max(end);
            self.buffer
                .try_reserve_exact(capacity - self.buffer.len())?;
            self.buffer.resize(end, Pixel([0; 4]));
        }
        self.used = end;
        let pixels = &mut self.buffer[offset..end];
        Ok(Raster { size, pixels })
    }

    fn revise(&mut self, rect: Rect) -> &[Pixel] {
        self.used -= rect.size.area();
        let (staged, update) = self.buffer.split_at_mut(self.used);
        for change in &self.changes {
            let Paint::Bitmap(at) = change.paint else {
                continue;
            };
            let size = change.rect.size;
            let pixels = &mut staged[at..at + size.area()];
            let mut raster = Raster { size, pixels };
            raster.revise(change.rect, rect, update);
        }
        update
    }

    fn flush(&mut self, mut target: Raster<'_>, old: Option<&[Pixel]>) -> Damage<Rect> {
        let mut damage = Damage::default();
        let mut prior = old;
        for change in self.changes.drain(..) {
            if old.is_some() {
                damage.add(change.rect);
            }
            change.apply(&mut target, &self.buffer, prior.take());
        }
        self.used = 0;
        damage
    }
}

#[derive(Clone, Copy)]
pub(super) enum Batch {
    Direct,
    Page(Page),
    Preview,
}

pub(super) struct Framebuffer {
    pub(super) size: ImageSize,
    storage: Storage,
    patches: Patches,
    pending: Pending,
    batch: Batch,
}

impl Framebuffer {
    pub(super) fn new(size: ImageSize) -> Self {
        Self {
            size,
            storage: Storage::default(),
            patches: Patches::default(),
            pending: Pending::Patches,
            batch: Batch::Direct,
        }
    }

    pub(super) fn begin(&mut self, next: Batch, count: u16) -> RfbResult<()> {
        match (self.batch, next) {
            (Batch::Page(prev), Batch::Page(page)) if page.follows(prev) => {}
            (_, Batch::Page(page)) if page.part != 0 => {
                return Err(VncError::InvalidImageData);
            }
            (Batch::Page(page), _) if !page.last => self.discard(),
            _ => {}
        }
        self.batch = next;
        let pending = self.patches.changes.len() + usize::from(count);
        if pending > BUFFER_BYTES / size_of::<Change>() {
            return Err(VncError::ResourceLimit);
        }
        Ok(())
    }

    pub(super) fn fill(&mut self, rect: Rect, color: Pixel) -> RfbResult<()> {
        if matches!(self.batch, Batch::Page(page) if page.revisable) {
            self.raster(rect)?.pixels.fill(color);
            return Ok(());
        }
        self.patches.discard_covered(rect);
        let paint = Paint::Solid(color);
        self.patches.changes.push(Change { rect, paint });
        Ok(())
    }

    pub(super) fn copy(&mut self, source: Rect, target: Rect) {
        if source == target {
            return;
        }
        let change = Change {
            rect: target,
            paint: Paint::Copy(source),
        };
        self.patches.changes.push(change);
    }

    pub(super) fn raster(&mut self, rect: Rect) -> RfbResult<Raster<'_>> {
        let size = rect.size;
        let direct = matches!(self.batch, Batch::Direct);
        let full = direct && size == self.size;
        if full {
            self.patches.clear();
        }
        let initial = match self.batch {
            Batch::Direct => true,
            Batch::Page(page) => !page.revisable,
            Batch::Preview => false,
        };
        let start = full || initial && self.storage.current.is_none();
        if start && matches!(self.pending, Pending::Patches) {
            let buffer = self.storage.acquire(self.size)?;
            self.pending = Pending::Replacement(buffer);
        }
        if let Pending::Replacement(buffer) = &mut self.pending {
            let pixels = Arc::get_mut(buffer).unwrap();
            if !self.patches.changes.is_empty() {
                let size = self.size;
                self.patches.flush(Raster { size, pixels }, None);
            }
            let [stride, _] = self.size.dimensions();
            if size.dimensions()[0] == stride {
                let start = rect.offset(stride);
                let pixels = &mut pixels[start..start + size.area()];
                return Ok(Raster { size, pixels });
            }
        }
        self.patches.discard_covered(rect);
        let offset = self.patches.used;
        let end = offset + size.area();
        if end > self.size.area() && !direct {
            return Err(VncError::ResourceLimit);
        }
        let paint = Paint::Bitmap(offset);
        self.patches.changes.push(Change { rect, paint });
        self.patches.allocate(size, self.size.area())
    }

    pub(super) fn overlay(&mut self, rect: Rect, id: u32) -> RfbResult<Raster<'_>> {
        let Batch::Page(page) = self.batch else {
            return Err(VncError::InvalidImageData);
        };
        if !page.revisable || page.last || id != page.generation {
            return Err(VncError::InvalidImageData);
        }
        if self.storage.current.is_none() {
            return Err(VncError::InvalidImageData);
        }
        self.pending = Pending::Overlay(rect);
        self.patches.allocate(rect.size, self.size.area())
    }

    fn apply_overlay(&mut self, rect: Rect) -> RfbResult<Frame> {
        let update = self.patches.revise(rect);
        let size = self.size;
        let mut buffer = self.storage.prepare(size, rect)?;
        let pixels = Arc::get_mut(&mut buffer).unwrap();
        let mut raster = Raster { size, pixels };
        raster.write(rect, update, rect.size.dimensions()[0]);
        Ok(self.storage.commit(size, buffer, Damage::from(rect)))
    }

    pub(super) fn discard(&mut self) {
        self.patches.clear();
        self.pending = Pending::Patches;
        self.batch = Batch::Direct;
    }

    pub(super) fn finish(&mut self) -> RfbResult<Option<Frame>> {
        if let Pending::Overlay(rect) = self.pending {
            self.pending = Pending::Patches;
            return self.apply_overlay(rect).map(Some);
        }
        if matches!(self.batch, Batch::Page(page) if !page.last) {
            return Ok(None);
        }
        self.batch = Batch::Direct;
        let size = self.size;
        let staged = std::mem::take(&mut self.pending);
        let (mut buffer, previous) = if let Pending::Replacement(buffer) = staged {
            (buffer, None)
        } else {
            let Some(first) = self.patches.changes.first() else {
                return Ok(None);
            };
            let buffer = self.storage.prepare(size, first.rect)?;
            (buffer, self.storage.current.as_deref())
        };
        let pixels = Arc::get_mut(&mut buffer).unwrap();
        let raster = Raster { size, pixels };
        let mut damage = self.patches.flush(raster, previous.map(Vec::as_slice));
        if previous.is_none() {
            damage = Damage::from(Rect::from(size));
        }
        Ok(Some(self.storage.commit(size, buffer, damage)))
    }
}
