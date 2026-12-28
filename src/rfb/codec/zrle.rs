use std::io::Read;
use std::ops::Range;

use super::color::Packing;
use super::stream::Block;
use crate::frame::Pixel;
use crate::rfb::framebuffer::Raster;
use crate::rfb::memory::Buffer;
use crate::rfb::{RfbResult, VncError};

const TILE: usize = 64;

pub(super) struct TileReader<'a> {
    block: Block<'a>,
    buffer: &'a mut [u8],
    ready: Range<usize>,
}

impl TileReader<'_> {
    pub(super) fn decode(
        block: Block<'_>,
        target: Raster<'_>,
        scratch: &mut Buffer,
    ) -> RfbResult<()> {
        let mut reader = TileReader {
            block,
            buffer: scratch.writable(TILE * TILE * 3 + 1)?,
            ready: 0..0,
        };
        reader.tiles(target)?;
        if !reader.ready.is_empty() {
            return Err(VncError::InvalidImageData);
        }
        reader.block.finish()?;
        Ok(())
    }

    fn tiles(&mut self, target: Raster<'_>) -> RfbResult<()> {
        let [stride, _] = target.size.dimensions();
        let mut palette = [Pixel([0; 4]); 127];
        for band in target.pixels.chunks_mut(stride * TILE) {
            let height = band.len() / stride;
            for x in (0..stride).step_by(TILE) {
                let width = (stride - x).min(TILE);
                let rows = band.chunks_exact_mut(stride);
                let target = rows.map(|row| &mut row[x..x + width]);
                let tile = Tile::read(self, &mut palette)?;
                tile.decode(self, target, [width, height])?;
            }
        }
        Ok(())
    }

    fn take(&mut self, length: usize) -> RfbResult<&[u8]> {
        if self.ready.start + length > self.ready.end {
            self.refill(length)?;
        }
        let start = self.ready.start;
        self.ready.start += length;
        Ok(&self.buffer[start..self.ready.start])
    }

    #[cold]
    fn refill(&mut self, length: usize) -> RfbResult<()> {
        self.buffer.copy_within(self.ready.clone(), 0);
        self.ready = 0..self.ready.len();
        while self.ready.end < length {
            let count = self.block.read(&mut self.buffer[self.ready.end..])?;
            if count == 0 {
                return Err(VncError::InvalidImageData);
            }
            self.ready.end += count;
        }
        Ok(())
    }

    fn colors(&mut self, target: &mut [Pixel]) -> RfbResult<()> {
        let data = self.take(target.len() * 3)?;
        for (pixel, &rgb) in target.iter_mut().zip(data.as_chunks::<3>().0) {
            *pixel = rgb.into();
        }
        Ok(())
    }

    fn color(&mut self) -> RfbResult<Pixel> {
        let rgb: [u8; 3] = self.take(3)?.try_into().unwrap();
        Ok(rgb.into())
    }

    fn packed<'r>(
        &mut self,
        mode: Packing,
        rows: impl Iterator<Item = &'r mut [Pixel]>,
        palette: &[Pixel],
    ) -> RfbResult<()> {
        for row in rows {
            let packed = self.take(mode.row_bytes(row.len()))?;
            mode.expand(palette, packed, row)?;
        }
        Ok(())
    }
}

enum Tile<'a> {
    Raw,
    Solid(Pixel),
    Packed(Packing, &'a [Pixel]),
    Runs(Option<&'a [Pixel]>),
}

impl<'a> Tile<'a> {
    fn read(reader: &mut TileReader<'_>, palette: &'a mut [Pixel]) -> RfbResult<Self> {
        let tag = reader.take(1)?[0];
        match tag {
            0 => return Ok(Self::Raw),
            1 => return Ok(Self::Solid(reader.color()?)),
            128 => return Ok(Self::Runs(None)),
            2..=16 | 130..=255 => {}
            _ => return Err(VncError::InvalidImageData),
        }
        let count = usize::from(tag & 127);
        let colors = &mut palette[..count];
        reader.colors(colors)?;
        let packing = match tag {
            2 => Packing::Bit,
            3..=4 => Packing::Pair,
            5..=16 => Packing::Nibble,
            _ => return Ok(Self::Runs(Some(colors))),
        };
        Ok(Self::Packed(packing, colors))
    }

    fn decode<'r>(
        self,
        reader: &mut TileReader<'_>,
        mut rows: impl Iterator<Item = &'r mut [Pixel]>,
        [width, height]: [usize; 2],
    ) -> RfbResult<()> {
        let palette = match self {
            Self::Raw => return rows.try_for_each(|row| reader.colors(row)),
            Self::Solid(color) => {
                rows.for_each(|row| row.fill(color));
                return Ok(());
            }
            Self::Packed(mode, colors) => return reader.packed(mode, rows, colors),
            Self::Runs(palette) => palette,
        };
        let mut remaining = width * height;
        let mut row = rows.next().ok_or(VncError::InvalidImageData)?;
        while remaining != 0 {
            let (color, mut length) = Self::run(reader, palette, remaining)?;
            remaining -= length;
            while length > row.len() {
                row.fill(color);
                length -= row.len();
                row = rows.next().ok_or(VncError::InvalidImageData)?;
            }
            let (run, tail) = row.split_at_mut(length);
            run.fill(color);
            row = tail;
        }
        Ok(())
    }

    fn run(
        reader: &mut TileReader<'_>,
        palette: Option<&[Pixel]>,
        limit: usize,
    ) -> RfbResult<(Pixel, usize)> {
        let color = if let Some(colors) = palette {
            let index = reader.take(1)?[0];
            let position = usize::from(index & 127);
            let color = *colors.get(position).ok_or(VncError::InvalidImageData)?;
            if index & 128 == 0 {
                return Ok((color, 1));
            }
            color
        } else {
            reader.color()?
        };
        let mut length = 1;
        loop {
            let part = reader.take(1)?[0];
            length += usize::from(part);
            if length > limit {
                return Err(VncError::InvalidImageData);
            }
            if part != 255 {
                return Ok((color, length));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::ImageSize;
    use crate::rfb::codec::stream::Inflater;
    use crate::rfb::protocol::Compression;

    #[test]
    fn partial_tile_reads_one_palette_index_per_row_and_rejects_extra_data() {
        let size = ImageSize::new(65, 2).unwrap();
        let mut scratch = Buffer::default();
        let mut decode = |data: &[u8]| -> RfbResult<_> {
            let mut encoded = [0; 128];
            let length = zstd_safe::compress(&mut encoded[..], data, 1).unwrap();
            let mut stream = Inflater::New(Compression::Zstd);
            let block = stream.reader(&encoded[..length]).unwrap();
            let mut pixels = [Pixel([0; 4]); 130];
            let target = Raster {
                size,
                pixels: &mut pixels,
            };
            TileReader::decode(block, target, &mut scratch)?;
            Ok(pixels)
        };
        let solid = [1, 10, 20, 30];
        let palette = [2, 1, 2, 3, 4, 5, 6];
        let mut data = Vec::from(solid);
        data.extend(palette);
        data.extend([0x80, 0]);
        let pixels = decode(&data).unwrap();
        let background = Pixel::from([10, 20, 30]);
        assert_eq!(pixels[..64], [background; 64]);
        assert_eq!(pixels[64], Pixel::from([4, 5, 6]));
        assert_eq!(pixels[65..129], [background; 64]);
        assert_eq!(pixels[129], Pixel::from([1, 2, 3]));
        data.push(0);
        assert!(matches!(decode(&data), Err(VncError::InvalidImageData)));
    }
}
