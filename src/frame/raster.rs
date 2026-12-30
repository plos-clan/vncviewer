use super::{ImageSize, Pixel, Rect};

pub(crate) struct Raster<'a> {
    pub(crate) size: ImageSize,
    pub(crate) pixels: &'a mut [Pixel],
}

impl Raster<'_> {
    pub(crate) fn write(&mut self, rect: Rect, source: &[Pixel], pitch: usize) {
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

    pub(crate) fn revise(&mut self, area: Rect, update: Rect, source: &[Pixel]) {
        let Some(overlap) = area.intersect(update) else {
            return;
        };
        let [pitch, _] = update.size.dimensions();
        let start = overlap.relative_to(update).offset(pitch);
        self.write(overlap.relative_to(area), &source[start..], pitch);
    }

    pub(crate) fn copy(&mut self, source: Rect, target: Rect) {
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

    pub(crate) fn restore(&mut self, area: Rect, src: &[Pixel], covered: Rect) {
        let [stride, _] = self.size.dimensions();
        let offset = area.offset(stride);
        let Some(overlap) = area.intersect(covered) else {
            self.write(area, &src[offset..], stride);
            return;
        };
        if overlap == area {
            return;
        }
        let [x, y] = area.origin.map(usize::from);
        let [w, h] = area.size.dimensions();
        let [start, top] = overlap.origin.map(usize::from);
        let [width, height] = overlap.size.dimensions();
        let end = start + width;
        let rows = top..top + height;
        let mut copy = |span: std::ops::Range<usize>| {
            self.pixels[span.clone()].copy_from_slice(&src[span]);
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

    pub(crate) fn fill(&mut self, rect: Rect, color: Pixel) {
        let [width, height] = rect.size.dimensions();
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
