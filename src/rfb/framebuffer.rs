use std::sync::Arc;

use bytemuck::allocation::try_zeroed_vec;
use smallvec::SmallVec;

use super::memory::BUFFER_BYTES;
use super::protocol::Page;
use super::{RfbResult, VncError};
use crate::frame::{Damage, Frame, ImageSize, Pixel, Rect};

pub(super) struct Raster<'a> {
    pub size: ImageSize,
    pub pixels: &'a mut [Pixel],
}

impl Raster<'_> {
    fn write(&mut self, rect: Rect, source: &[Pixel], pitch: usize) {
        let [stride, _] = self.size.dimensions();
        let [width, height] = rect.size.dimensions();
        let dest = &mut self.pixels[rect.offset(stride)..];
        if width == stride && pitch == stride {
            let len = width * height;
            dest[..len].copy_from_slice(&source[..len]);
            return;
        }
        let pairs = dest.chunks_mut(stride).zip(source.chunks(pitch));
        for (out, row) in pairs.take(height) {
            out[..width].copy_from_slice(&row[..width]);
        }
    }

    fn revise(&mut self, area: Rect, update: Rect, source: &[Pixel]) {
        let [x, y] = area.origin.map(usize::from);
        let [left, top] = update.origin.map(usize::from);
        let [width, height] = area.size.dimensions();
        let [pitch, lines] = update.size.dimensions();
        let start = x.max(left);
        let row = y.max(top);
        let columns = start..(x + width).min(left + pitch);
        let rows = row..(y + height).min(top + lines);
        if columns.is_empty() || rows.is_empty() {
            return;
        }
        let from = (row - top) * pitch + start - left;
        let to = (row - y) * width + start - x;
        let dest = self.pixels[to..].chunks_mut(width);
        let src = source[from..].chunks(pitch);
        for (dst, line) in dest.zip(src).take(rows.len()) {
            dst[..columns.len()].copy_from_slice(&line[..columns.len()]);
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

    fn restore(&mut self, area: Rect, source: &[Pixel], covered: Option<Rect>) {
        let [stride, _] = self.size.dimensions();
        let offset = area.offset(stride);
        let Some(target) = covered else {
            self.write(area, &source[offset..], stride);
            return;
        };
        if target.covers(area) {
            return;
        }
        let [x, y] = area.origin.map(usize::from);
        let [w, h] = area.size.dimensions();
        let [left, top] = target.origin.map(usize::from);
        let [width, height] = target.size.dimensions();
        let start = left.max(x);
        let end = (left + width).min(x + w);
        let rows = y.max(top)..(y + h).min(top + height);
        if rows.is_empty() || start >= end {
            self.write(area, &source[offset..], stride);
            return;
        }
        let mut copy = |span: std::ops::Range<usize>| {
            self.pixels[span.clone()].copy_from_slice(&source[span]);
        };
        for row in y..y + h {
            let base = row * stride;
            if !rows.contains(&row) {
                copy(base + x..base + x + w);
            } else {
                copy(base + x..base + start);
                copy(base + end..base + x + w);
            }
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
    fn allocate(size: ImageSize) -> RfbResult<Arc<Vec<Pixel>>> {
        let buffer = try_zeroed_vec(size.area()).map_err(|_| VncError::ResourceLimit)?;
        Ok(Arc::new(buffer))
    }

    fn overwrite(&mut self, size: ImageSize) -> RfbResult<Raster<'_>> {
        if self.spare.is_empty() || Arc::get_mut(&mut self.spare).is_none() {
            self.spare = Self::allocate(size)?;
        }
        let pixels = Arc::get_mut(&mut self.spare).unwrap();
        Ok(Raster { size, pixels })
    }

    fn rotate(&mut self, size: ImageSize, covered: Option<Rect>) -> RfbResult<()> {
        let mut stale = std::mem::take(&mut self.stale);
        std::mem::swap(&mut self.current, &mut self.spare);
        if self.current.is_empty() || Arc::get_mut(&mut self.current).is_none() {
            self.current = Self::allocate(size)?;
            stale = Damage::from(Rect::from(size));
        }
        let pixels = Arc::get_mut(&mut self.current).unwrap();
        let mut raster = Raster { size, pixels };
        for rect in stale.regions {
            raster.restore(rect, &self.spare, covered);
        }
        Ok(())
    }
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
    overlay: Option<Rect>,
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
            overlay: None,
        }
    }

    pub(super) fn begin(&mut self, next: Batch, count: u16) -> RfbResult<()> {
        match next {
            Batch::Page(page) if page.part != 0 => {
                let Batch::Page(previous) = self.batch else {
                    return Err(VncError::InvalidImageData);
                };
                let follows = previous.part.checked_add(1) == Some(page.part);
                let same = previous.generation == page.generation;
                if !same || previous.revisable != page.revisable {
                    return Err(VncError::InvalidImageData);
                }
                if previous.last || !follows {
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

    pub(super) fn fill(&mut self, rect: Rect, color: Pixel) -> RfbResult<()> {
        if matches!(self.batch, Batch::Page(page) if page.revisable) {
            self.raster(rect)?.pixels.fill(color);
            return Ok(());
        }
        self.discard_covered(rect);
        let paint = Paint::Solid(color);
        self.changes.push(Change { rect, paint });
        Ok(())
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

    pub(super) fn raster(&mut self, rect: Rect) -> RfbResult<Raster<'_>> {
        let size = rect.size;
        let direct = matches!(self.batch, Batch::Direct);
        if direct && size == self.size {
            self.changes.clear();
            self.used = 0;
            self.whole = true;
        }
        let [stride, _] = self.size.dimensions();
        let full_width = size.dimensions()[0] == stride;
        if self.whole && full_width && self.changes.is_empty() {
            let start = rect.offset(stride);
            let raster = self.storage.overwrite(self.size)?;
            let pixels = &mut raster.pixels[start..start + size.area()];
            return Ok(Raster { size, pixels });
        }
        self.discard_covered(rect);
        let offset = self.used;
        let end = offset + size.area();
        if end > self.size.area() && !direct {
            return Err(VncError::ResourceLimit);
        }
        self.used = end;
        let paint = Paint::Bitmap(offset);
        self.changes.push(Change { rect, paint });
        self.allocate(offset, size)
    }

    pub(super) fn overlay(&mut self, rect: Rect, id: u32) -> RfbResult<Raster<'_>> {
        let Batch::Page(page) = self.batch else {
            return Err(VncError::InvalidImageData);
        };
        if !page.revisable || page.last || id != page.generation {
            return Err(VncError::InvalidImageData);
        }
        self.overlay = Some(rect);
        self.allocate(self.used, rect.size)
    }

    fn allocate(&mut self, offset: usize, size: ImageSize) -> RfbResult<Raster<'_>> {
        let end = offset + size.area();
        let limit = BUFFER_BYTES / size_of::<Pixel>();
        if end > limit {
            return Err(VncError::ResourceLimit);
        }
        if end > self.buffer.len() {
            let capacity = end.next_power_of_two().min(self.size.area()).max(end);
            self.buffer
                .try_reserve_exact(capacity - self.buffer.len())?;
            self.buffer.resize(end, Pixel([0; 4]));
        }
        let pixels = &mut self.buffer[offset..end];
        Ok(Raster { size, pixels })
    }

    fn apply_overlay(&mut self, rect: Rect, target: &mut Damage<Rect>) {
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
        let size = self.size;
        let pixels = Arc::get_mut(&mut self.storage.current).unwrap();
        let mut raster = Raster { size, pixels };
        raster.write(rect, update, rect.size.dimensions()[0]);
        target.add(rect);
        self.storage.stale.add(rect);
    }

    fn apply(&mut self, damage: &mut Damage<Rect>) -> RfbResult<()> {
        let size = self.size;
        let storage = &mut self.storage;
        let mut previous = None;
        if self.whole {
            std::mem::swap(&mut storage.current, &mut storage.spare);
        } else if storage.current.is_empty() {
            storage.current = Storage::allocate(size)?;
            self.whole = true;
        } else if Arc::get_mut(&mut storage.current).is_none() {
            let first = self.changes.first().filter(|_| self.overlay.is_none());
            let covered = self.overlay.or_else(|| first.map(|change| change.rect));
            storage.rotate(size, covered)?;
            if let Some(Change {
                paint: Paint::Copy(from),
                ..
            }) = first
            {
                let stride = size.dimensions()[0];
                let offset = from.offset(stride);
                previous = Some((&storage.spare[offset..], stride));
            }
        }
        if self.whole {
            *damage = Damage::from(Rect::from(self.size));
            storage.stale = damage.clone();
        }
        if let Some(rect) = self.overlay.take() {
            self.apply_overlay(rect, damage);
            return Ok(());
        }
        let pixels = Arc::get_mut(&mut storage.current).unwrap();
        let mut raster = Raster { size, pixels };
        for change in self.changes.drain(..) {
            if !self.whole {
                damage.add(change.rect);
                storage.stale.add(change.rect);
            }
            if let Some((source, stride)) = previous.take() {
                raster.write(change.rect, source, stride);
            } else {
                raster.apply(change, &self.buffer);
            }
        }
        self.used = 0;
        Ok(())
    }

    pub(super) fn discard(&mut self) {
        if self.whole {
            self.storage.stale = Damage::from(Rect::from(self.size));
        }
        self.overlay = None;
        self.changes.clear();
        self.used = 0;
        self.whole = false;
        self.batch = Batch::Direct;
    }

    pub(super) fn finish(&mut self) -> RfbResult<Option<Frame>> {
        if self.overlay.is_none() {
            if matches!(self.batch, Batch::Page(page) if !page.last) {
                return Ok(None);
            }
            self.batch = Batch::Direct;
            if self.changes.is_empty() && !self.whole {
                return Ok(None);
            }
        }
        let mut damage = Damage::default();
        self.apply(&mut damage)?;
        self.whole = false;
        let frame = Frame {
            size: self.size,
            pixels: self.storage.current.clone(),
            damage,
        };
        Ok(Some(frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_copy_preserves_border_and_ordered_reads() {
        let size = ImageSize::new(6, 4).unwrap();
        let block = ImageSize::new(4, 2).unwrap();
        let area = |x, y| Rect::within([x, y], block, size).unwrap();
        let mut fb = Framebuffer::new(size);
        let original: Vec<_> = (0..24).map(|n| Pixel([n; 4])).collect();
        let pixels = fb.raster(size.into()).unwrap().pixels;
        pixels.copy_from_slice(&original);
        let held = fb.finish().unwrap().unwrap();
        fb.copy(area(0, 0), area(1, 1));
        fb.copy(area(1, 1), area(2, 2));
        let frame = fb.finish().unwrap().unwrap();
        let mut expected = original.clone();
        expected[7..11].copy_from_slice(&original[..4]);
        expected[13..17].copy_from_slice(&original[6..10]);
        expected[14..18].copy_from_slice(&original[..4]);
        expected[20..24].copy_from_slice(&original[6..10]);
        assert_eq!(*frame.pixels, expected);
        assert_eq!(*held.pixels, original);
    }

    #[test]
    fn replacing_a_page_reads_the_last_complete_frame() {
        let size = ImageSize::new(3, 1).unwrap();
        let pixel = ImageSize::new(1, 1).unwrap();
        let left = Rect::within([0, 0], pixel, size).unwrap();
        let center = Rect::within([1, 0], pixel, size).unwrap();
        let right = Rect::within([2, 0], pixel, size).unwrap();
        let red = Pixel([220, 31, 13, 255]);
        let blue = Pixel([0, 48, 120, 255]);
        let mut desktop = Framebuffer::new(size);
        desktop.fill(Rect::from(size), red).unwrap();
        let shown = desktop.finish().unwrap().unwrap();
        let held = shown.pixels;

        let old = Page {
            generation: 1,
            revisable: false,
            part: 0,
            last: false,
        };
        desktop.begin(Batch::Page(old), 2).unwrap();
        desktop.fill(left, blue).unwrap();
        assert!(desktop.finish().unwrap().is_none());
        desktop.begin(Batch::Direct, 2).unwrap();
        desktop.copy(left, center);
        desktop.raster(right).unwrap().pixels[0] = blue;
        let shown = desktop.finish().unwrap().unwrap();
        let expected = [red, red, blue];
        assert_eq!(shown.pixels.as_slice(), expected);
        assert_eq!(held.as_slice(), [red; 3]);
        let stale = Page {
            part: 1,
            last: true,
            ..old
        };
        assert!(desktop.begin(Batch::Page(stale), 2).is_err());
    }

    #[test]
    fn disjoint_feedback_survives_a_skipped_generation() {
        let size = ImageSize::new(2, 1).unwrap();
        let tile = ImageSize::new(1, 1).unwrap();
        let left = Rect::within([0, 0], tile, size).unwrap();
        let right = Rect::within([1, 0], tile, size).unwrap();
        let dark = Pixel([8, 13, 17, 255]);
        let light = Pixel([56, 92, 147, 255]);
        let mut desktop = Framebuffer::new(size);
        desktop.fill(Rect::from(size), dark).unwrap();
        desktop.finish().unwrap();
        let page = Page {
            generation: 9,
            part: 0,
            last: false,
            revisable: true,
        };
        desktop.begin(Batch::Page(page), 2).unwrap();
        desktop.fill(left, light).unwrap();
        assert!(desktop.finish().unwrap().is_none());
        let expected = [dark, light];
        for _ in 0..2 {
            desktop.overlay(right, 9).unwrap().pixels.fill(light);
            let shown = desktop.finish().unwrap().unwrap();
            assert_eq!(shown.pixels.as_slice(), expected);
        }
        desktop.discard();
        assert!(desktop.overlay(right, 9).is_err());
        desktop.begin(Batch::Direct, 1).unwrap();
        desktop.copy(right, left);
        let shown = desktop.finish().unwrap().unwrap();
        assert_eq!(shown.pixels.as_slice(), [light, light]);
    }

    #[test]
    fn overlapping_feedback_survives_repair_without_leaking_into_next_generation() {
        let size = ImageSize::new(6, 3).unwrap();
        let screen = Rect::from(size);
        let patch = ImageSize::new(3, 2).unwrap();
        let rect = Rect::within([2, 0], patch, size).unwrap();
        let left = Rect::within([0, 0], patch, size).unwrap();
        let blue = Pixel([0, 0, 128, 255]);
        let gray = Pixel([64, 64, 64, 255]);
        let green = Pixel([33, 230, 33, 255]);
        let mut desktop = Framebuffer::new(size);
        desktop.fill(screen, blue).unwrap();
        let shown = desktop.finish().unwrap().unwrap();
        let held = shown.pixels;
        let page = Page {
            generation: 11,
            part: 0,
            last: false,
            revisable: true,
        };
        desktop.begin(Batch::Page(page), 2).unwrap();
        desktop.raster(left).unwrap().pixels.fill(gray);
        assert!(desktop.finish().unwrap().is_none());
        assert!(desktop.overlay(rect, 10).is_err());
        desktop.overlay(rect, 11).unwrap().pixels.fill(green);
        let shown = desktop.finish().unwrap().unwrap();
        let visible = shown.pixels;
        assert_eq!(visible[0], blue);
        assert_eq!(visible[2], green);
        let end = Page {
            part: 1,
            last: true,
            ..page
        };
        desktop.begin(Batch::Page(end), 2).unwrap();
        let result = desktop.finish().unwrap().unwrap();
        let expected = [gray, gray, green, green, green, blue];
        assert_eq!(result.pixels[..6], expected);
        assert_eq!(result.pixels[6..12], expected);
        assert_eq!(held.as_slice(), [blue; 18]);
        assert_eq!(visible[0], blue);
        assert!(desktop.overlay(rect, 11).is_err());
        desktop.begin(Batch::Direct, 1).unwrap();
        desktop.raster(screen).unwrap().pixels.fill(gray);
        let shown = desktop.finish().unwrap().unwrap();
        assert_eq!(shown.pixels.as_slice(), [gray; 18]);
    }

    #[test]
    fn failed_full_frame_never_becomes_a_copy_source() {
        let size = ImageSize::new(3, 1).unwrap();
        let original = Pixel([1, 2, 3, 255]);
        let failed = Pixel([4, 5, 6, 255]);
        let mut desktop = Framebuffer::new(size);
        desktop.fill(Rect::from(size), original).unwrap();
        desktop.finish().unwrap();
        desktop.begin(Batch::Direct, 2).unwrap();
        desktop
            .raster(Rect::from(size))
            .unwrap()
            .pixels
            .fill(failed);
        desktop.discard();
        let one = ImageSize::new(1, 1).unwrap();
        let left = Rect::within([0, 0], one, size).unwrap();
        let right = Rect::within([2, 0], one, size).unwrap();
        desktop.copy(left, right);
        let shown = desktop.finish().unwrap().unwrap();
        assert_eq!(shown.pixels.as_slice(), [original; 3]);
    }
}
