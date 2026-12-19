use std::sync::Arc;

use smallvec::SmallVec;

use super::VncError;
use super::memory::BUFFER_BYTES;
use super::protocol::Page;
use crate::frame::{Damage, Frame, ImageSize, Pixel, Rect};

pub(super) struct Raster<'a> {
    pub size: ImageSize,
    pub pixels: &'a mut [Pixel],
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

impl Raster<'_> {
    fn write(&mut self, rect: Rect, source: &[Pixel], pitch: usize) {
        let [stride, _] = self.size.dimensions();
        let [width, height] = rect.size.dimensions();
        let dest = &mut self.pixels[rect.offset(stride)..];
        if width == stride {
            let len = width * height;
            dest[..len].copy_from_slice(&source[..len]);
            return;
        }
        let pairs = dest.chunks_mut(stride).zip(source.chunks(pitch));
        for (out, row) in pairs.take(height) {
            out[..width].copy_from_slice(&row[..width]);
        }
    }

    fn copy(&mut self, source: Rect, target: Rect) {
        let [stride, _] = self.size.dimensions();
        let [width, height] = target.size.dimensions();
        let from = source.offset(stride);
        let to = target.offset(stride);
        if width == stride {
            self.pixels.copy_within(from..from + width * height, to);
            return;
        }
        let row = |index: usize| {
            let start = from + index * stride;
            self.pixels
                .copy_within(start..start + width, to + index * stride);
        };
        if to > from {
            (0..height).rev().for_each(row);
        } else {
            (0..height).for_each(row);
        }
    }

    fn apply(&mut self, change: Change, source: &[Pixel]) {
        let rect = change.rect;
        let [width, height] = rect.size.dimensions();
        let color = match change.paint {
            Paint::Copy(origin) => return self.copy(origin, rect),
            Paint::Bitmap(start) => return self.write(rect, &source[start..], width),
            Paint::Solid(color) => color,
        };
        let [stride, _] = self.size.dimensions();
        let to = rect.offset(stride);
        if width == stride {
            self.pixels[to..to + width * height].fill(color);
            return;
        }
        for row in self.pixels[to..].chunks_mut(stride).take(height) {
            row[..width].fill(color);
        }
    }
}

#[derive(Default)]
struct Storage {
    current: Arc<Vec<Pixel>>,
    spare: Arc<Vec<Pixel>>,
    stale: Damage<Rect>,
}

impl Storage {
    fn overwrite(&mut self, size: ImageSize) -> Result<Raster<'_>, VncError> {
        if Arc::get_mut(&mut self.current).is_none() {
            std::mem::swap(&mut self.current, &mut self.spare);
        }
        let shared = Arc::get_mut(&mut self.current).is_none();
        if shared || self.current.is_empty() {
            self.current = Arc::new(size.pixels()?);
        }
        let pixels = Arc::get_mut(&mut self.current).unwrap();
        Ok(Raster { size, pixels })
    }

    fn rotate(&mut self, size: ImageSize) -> Result<(), VncError> {
        let stale = std::mem::take(&mut self.stale);
        std::mem::swap(&mut self.current, &mut self.spare);
        let reusable = Arc::get_mut(&mut self.current).filter(|pixels| !pixels.is_empty());
        let Some(pixels) = reusable else {
            let mut copy = Vec::new();
            copy.try_reserve_exact(self.spare.len())?;
            copy.extend_from_slice(&self.spare);
            self.current = Arc::new(copy);
            return Ok(());
        };
        let [stride, _] = size.dimensions();
        let mut raster = Raster { size, pixels };
        for rect in stale.regions {
            let start = rect.offset(stride);
            raster.write(rect, &self.spare[start..], stride);
        }
        Ok(())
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
    buffer: Vec<Pixel>,
    used: usize,
    changes: SmallVec<[Change; 4]>,
    whole: bool,
    batch: Batch,
}

impl Framebuffer {
    pub(super) fn new(size: ImageSize) -> Self {
        Self {
            size,
            storage: Storage::default(),
            buffer: Vec::new(),
            used: 0,
            changes: SmallVec::new(),
            whole: false,
            batch: Batch::Direct,
        }
    }

    pub(super) fn begin(&mut self, next: Batch, count: u16) -> Result<(), VncError> {
        match next {
            Batch::Page(page) if page.part != 0 => {
                let Batch::Page(previous) = self.batch else {
                    return Err(VncError::InvalidImageData);
                };
                let follows = previous.part.checked_add(1) == Some(page.part);
                if previous.last || previous.generation != page.generation || !follows {
                    return Err(VncError::InvalidImageData);
                }
            }
            _ if matches!(self.batch, Batch::Page(p) if !p.last) => self.discard(),
            _ => {}
        }
        self.batch = next;
        let pending = self.changes.len() + usize::from(count);
        if pending > BUFFER_BYTES / size_of::<Change>() {
            return Err(VncError::ResourceLimit);
        }
        Ok(())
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

    pub(super) fn fill(&mut self, rect: Rect, color: Pixel) {
        self.discard_covered(rect);
        let paint = Paint::Solid(color);
        self.changes.push(Change { rect, paint });
    }

    pub(super) fn copy(&mut self, source: Rect, target: Rect) {
        if source == target && !self.storage.current.is_empty() {
            return;
        }
        let change = Change {
            rect: target,
            paint: Paint::Copy(source),
        };
        self.changes.push(change);
    }

    pub(super) fn raster(&mut self, rect: Rect) -> Result<Raster<'_>, VncError> {
        let size = rect.size;
        let direct = matches!(self.batch, Batch::Direct);
        if direct && size == self.size {
            self.changes.clear();
            self.used = 0;
            self.whole = true;
        }
        let [stride, _] = self.size.dimensions();
        let full_width = size.dimensions()[0] == stride;
        let writing = self.whole || self.storage.current.is_empty();
        if direct && full_width && writing && self.changes.is_empty() {
            self.whole = true;
            let start = rect.offset(stride);
            let raster = self.storage.overwrite(self.size)?;
            let pixels = &mut raster.pixels[start..start + size.area()];
            return Ok(Raster { size, pixels });
        }
        self.discard_covered(rect);
        if self.used + size.area() > self.size.area() {
            if !direct {
                return Err(VncError::ResourceLimit);
            }
            self.whole = true;
            self.apply(&mut Damage::default())?;
        }
        let offset = self.used;
        let end = offset + size.area();
        if end > self.buffer.len() {
            let capacity = end.next_power_of_two().min(self.size.area());
            self.buffer
                .try_reserve_exact(capacity - self.buffer.len())?;
            self.buffer.resize(end, Pixel([0; 4]));
        }
        self.used = end;
        let paint = Paint::Bitmap(offset);
        self.changes.push(Change { rect, paint });
        let pixels = &mut self.buffer[offset..end];
        Ok(Raster { size, pixels })
    }

    fn apply(&mut self, damage: &mut Damage<Rect>) -> Result<(), VncError> {
        let size = self.size;
        let storage = &mut self.storage;
        if storage.current.is_empty() {
            storage.current = Arc::new(self.size.pixels()?);
            self.whole = true;
        } else if Arc::get_mut(&mut storage.current).is_none() {
            storage.rotate(size)?;
        }
        if self.whole {
            *damage = Damage::from(Rect::from(self.size));
            storage.stale = damage.clone();
        }
        let pixels = Arc::get_mut(&mut storage.current).unwrap();
        let mut raster = Raster { size, pixels };
        for change in self.changes.drain(..) {
            if !self.whole {
                damage.add(change.rect);
                storage.stale.add(change.rect);
            }
            raster.apply(change, &self.buffer);
        }
        self.used = 0;
        Ok(())
    }

    pub(super) fn discard(&mut self) {
        self.changes.clear();
        self.used = 0;
        self.whole = false;
        self.batch = Batch::Direct;
    }

    pub(super) fn finish(&mut self, published: &mut Option<Frame>) -> Result<bool, VncError> {
        if matches!(self.batch, Batch::Page(page) if !page.last) {
            return Ok(false);
        }
        self.batch = Batch::Direct;
        if self.changes.is_empty() && !self.whole {
            return Ok(false);
        }
        let mut damage = published
            .take()
            .filter(|frame| !self.whole && frame.size == self.size)
            .map(|frame| frame.damage)
            .unwrap_or_default();
        self.apply(&mut damage)?;
        self.whole = false;
        let frame = Frame {
            size: self.size,
            pixels: self.storage.current.clone(),
            damage,
        };
        *published = Some(frame);
        Ok(true)
    }
}
