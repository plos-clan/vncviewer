use std::ops::Range;

use emath::Rect;
use rayon::prelude::*;

use super::{Canvas, Desktop};
use crate::frame::Pixel;

#[derive(Default)]
struct Axis {
    input: usize,
    taps: usize,
    starts: Vec<usize>,
    weights: Vec<u16>,
}

impl Axis {
    const UNIT: u16 = 1 << 8;
    const ROUND: u64 = 0x0080_0080_0080_0080;

    fn prepare(&mut self, input: usize, output: usize) {
        if self.input == input && self.starts.len() == output {
            return;
        }
        self.input = input;
        let remainder = input % output;
        let staggered = remainder != 0 && !output.is_multiple_of(remainder);
        self.taps = input.div_ceil(output) + usize::from(staggered);
        self.starts.clear();
        self.weights.clear();
        self.starts.reserve(output);
        self.weights.reserve(output * self.taps);
        for pos in 0..output {
            let first = if self.taps == 1 {
                self.weights.push(Self::UNIT);
                pos / (output / input)
            } else if input > output {
                self.coverage(pos, output)
            } else {
                self.linear(pos, output)
            };
            self.starts.push(first);
        }
    }

    fn coverage(&mut self, pos: usize, output: usize) -> usize {
        let start = pos * self.input;
        let end = start + self.input;
        let first = (start / output).min(self.input - self.taps);
        let mut previous = 0;
        for i in first..first + self.taps {
            let overlap = ((i + 1) * output).min(end).saturating_sub(start);
            let scaled = overlap * usize::from(Self::UNIT) + self.input / 2;
            let total = (scaled / self.input) as u16;
            self.weights.push(total - previous);
            previous = total;
        }
        first
    }

    fn linear(&mut self, pos: usize, output: usize) -> usize {
        let ratio = self.input as f64 / output as f64;
        let center = (pos as f64 + 0.5) * ratio - 0.5;
        let at = center.clamp(0.0, (self.input - 1) as f64);
        let first = (at as usize).min(self.input - 2);
        let right = ((at - first as f64) * f64::from(Self::UNIT)).round() as u16;
        self.weights.extend([Self::UNIT - right, right]);
        first
    }

    fn source(&self, offset: usize, count: usize) -> Range<usize> {
        self.starts[offset]..self.starts[offset + count - 1] + self.taps
    }

    fn vertical(&self, y: usize, src: &[Pixel], pitch: usize, row: &mut [u64]) {
        let index = y * self.taps;
        let weights = &self.weights[index..index + self.taps];
        let start = self.starts[y] * pitch;
        let bytes = bytemuck::cast_slice::<Pixel, u8>(&src[start..]);
        let channels = bytemuck::cast_slice_mut::<u64, u16>(row);
        let step = pitch * size_of::<Pixel>();
        let mut lines = bytes.chunks(step);
        let top = lines.next().unwrap();
        if let &[a, b] = weights {
            let pairs = top.iter().zip(lines.next().unwrap());
            for (dst, (&x, &y)) in channels.iter_mut().zip(pairs) {
                let sum = u16::from(x) * a + u16::from(y) * b;
                *dst = (sum + 128) >> 8;
            }
            return;
        }
        if let &[a, b, c] = weights {
            let pairs = top.iter().zip(lines.next().unwrap());
            let triples = pairs.zip(lines.next().unwrap());
            for (dst, ((&x, &y), &z)) in channels.iter_mut().zip(triples) {
                let sum = u16::from(x) * a + u16::from(y) * b;
                *dst = (sum + u16::from(z) * c + 128) >> 8;
            }
            return;
        }
        let first = weights[0];
        for (dst, &pixel) in channels.iter_mut().zip(top) {
            *dst = u16::from(pixel) * first;
        }
        for (line, &weight) in lines.zip(&weights[1..]) {
            if weight == 0 {
                continue;
            }
            for (dst, &pixel) in channels.iter_mut().zip(line) {
                *dst += u16::from(pixel) * weight;
            }
        }
        for channel in channels {
            *channel = (*channel + 128) >> 8;
        }
    }

    fn horizontal(&self, x: usize, row: &[u64], dst: &mut [u32]) {
        let weights = &self.weights[x * self.taps..];
        let indices = &self.starts[x..x + dst.len()];
        let samples = dst.iter_mut().zip(indices);
        let packed = |sum: u64| {
            let channels = (sum + Self::ROUND) >> 8;
            let [r, g, b, _] = bytemuck::cast::<_, [u16; 4]>(channels);
            u32::from_be_bytes([0, r as u8, g as u8, b as u8])
        };
        if self.taps == 2 {
            for ((dst, &i), &[a, b]) in samples.zip(weights.as_chunks().0) {
                let [x, y] = row[i..].first_chunk().unwrap();
                *dst = packed(x * u64::from(a) + y * u64::from(b));
            }
            return;
        }
        if self.taps == 3 {
            for ((dst, &i), &[a, b, c]) in samples.zip(weights.as_chunks().0) {
                let [x, y, z] = row[i..].first_chunk().unwrap();
                let pair = x * u64::from(a) + y * u64::from(b);
                *dst = packed(pair + z * u64::from(c));
            }
            return;
        }
        for ((dst, &i), group) in samples.zip(weights.chunks_exact(self.taps)) {
            let pixels = group.iter().zip(&row[i..]);
            let sum = pixels.map(|(&w, &v)| u64::from(w) * v).sum();
            *dst = packed(sum);
        }
    }
}

#[derive(Default)]
pub(super) struct Scaler {
    columns: Axis,
    rows: Axis,
    workspace: Vec<u64>,
}

impl Scaler {
    const STRIP_PIXELS: usize = 64 * 1024;

    pub(super) fn paint(&mut self, image: &Desktop, canvas: &mut Canvas<'_>, dest: Rect) {
        let view = image.transform.to();
        let [width, height] = image.frame.size.dimensions();
        self.columns.prepare(width, view.width() as usize);
        self.rows.prepare(height, view.height() as usize);

        let offset = dest.min - view.min;
        let x = offset.x as usize;
        let y = offset.y as usize;
        let target = dest.width() as usize;
        let height = dest.height() as usize;
        let columns = self.columns.source(x, target);
        let rows = self.rows.source(y, height);
        let source = &image.frame.pixels[columns.start..];
        let (pitch, pixels) = canvas.band(dest);
        let work = (columns.len() * rows.len()).max(target * height);
        let strips = work / Self::STRIP_PIXELS;
        let tasks = if strips < 2 {
            1
        } else {
            strips.min(height).min(rayon::current_num_threads())
        };
        let lines = height.div_ceil(tasks);
        let needed = width * tasks;
        if self.workspace.len() < needed {
            self.workspace.resize(needed, 0);
        }
        let render = |index: usize, out: &mut [u32], row: &mut [u64]| {
            let top = y + index * lines;
            for (i, dst) in out.chunks_mut(pitch).enumerate() {
                let line = &mut row[columns.clone()];
                self.rows.vertical(top + i, source, width, line);
                self.columns.horizontal(x, row, &mut dst[..target]);
            }
        };
        if tasks == 1 {
            return render(0, pixels, &mut self.workspace);
        }
        let strips = pixels.par_chunks_mut(pitch * lines);
        let rows = self.workspace.par_chunks_mut(width);
        strips.zip(rows).enumerate().for_each(|(i, (out, row))| {
            render(i, out, row);
        });
    }
}
