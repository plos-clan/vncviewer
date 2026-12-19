use std::io::Read;
use tokio::io::AsyncReadExt;
use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::Scratch;
use super::color::Packing;
use super::stream::Inflater;
use crate::frame::{Pixel, Rect};
use crate::rfb::VncError;
use crate::rfb::framebuffer::{Framebuffer, Raster};
use crate::rfb::memory::PayloadRead;

pub(super) struct Decoder<'a> {
    pub streams: &'a mut [Inflater; 4],
    pub scratch: &'a mut Scratch,
}

impl Decoder<'_> {
    pub(super) async fn decode(
        &mut self,
        input: &mut impl PayloadRead,
        frame: &mut Framebuffer,
        rect: Rect,
    ) -> Result<(), VncError> {
        let control = input.read_u8().await?;
        for (index, stream) in self.streams.iter_mut().enumerate() {
            if control & (1 << index) != 0 {
                stream.reset()?;
            }
        }
        let mode = control >> 4;
        if mode == 9 {
            let data = input.tight_block(&mut self.scratch.payload).await?;
            return Self::jpeg(data, frame.raster(rect)?);
        }
        self.basic(mode, input, frame, rect).await
    }

    fn jpeg(data: &[u8], target: Raster<'_>) -> Result<(), VncError> {
        let [width, height] = target.size.dimensions();
        let options = DecoderOptions::default()
            .set_max_width(width)
            .set_max_height(height)
            .set_strict_mode(true)
            .jpeg_set_out_colorspace(ColorSpace::RGBA);
        let source = ZCursor::new(data);
        let mut decoder = JpegDecoder::new_with_options(source, options);
        decoder.decode_headers()?;
        if decoder.dimensions() != Some((width, height)) {
            return Err(VncError::InvalidImageData);
        }
        if decoder.output_colorspace() != Some(ColorSpace::RGBA) {
            return Err(VncError::InvalidImageData);
        }
        decoder.decode_into(bytemuck::cast_slice_mut(target.pixels))?;
        Ok(())
    }

    async fn basic(
        &mut self,
        control: u8,
        input: &mut impl PayloadRead,
        frame: &mut Framebuffer,
        rect: Rect,
    ) -> Result<(), VncError> {
        if control == 8 {
            let mut color = [0u8; 3];
            input.read_exact(bytemuck::bytes_of_mut(&mut color)).await?;
            frame.fill(rect, color.into());
            return Ok(());
        }
        if control > 7 {
            return Err(VncError::InvalidImageData);
        }
        let stream = usize::from(control & 3);
        let filter = if control & 4 == 0 {
            0
        } else {
            input.read_u8().await?
        };
        let target = frame.raster(rect)?;
        if filter == 1 {
            return self.indexed(target, stream, input).await;
        }
        if filter > 2 {
            return Err(VncError::InvalidImageData);
        }
        let bytes = rect.size.area() * 3;
        let data = self.read_data(input, stream, bytes).await?;
        let samples = bytemuck::cast_slice(data);
        if filter == 2 {
            Self::gradient(target, samples);
        } else {
            for (pixel, &sample) in target.pixels.iter_mut().zip(samples) {
                *pixel = sample.into();
            }
        }
        Ok(())
    }

    async fn indexed(
        &mut self,
        target: Raster<'_>,
        stream: usize,
        input: &mut impl PayloadRead,
    ) -> Result<(), VncError> {
        let colors = usize::from(input.read_u8().await?) + 1;
        let mut samples = [[0u8; 3]; 256];
        let samples = &mut samples[..colors];
        input.read_exact(bytemuck::cast_slice_mut(samples)).await?;
        let [width, height] = target.size.dimensions();
        let packing = match colors {
            2 => Packing::Bit,
            _ => Packing::Byte,
        };
        let stride = packing.row_bytes(width);
        let data = self.read_data(input, stream, stride * height).await?;
        let mut palette = [Pixel([0; 4]); 256];
        let palette = &mut palette[..colors];
        for (color, &sample) in palette.iter_mut().zip(samples.iter()) {
            *color = sample.into();
        }
        if colors != 2 || width.is_multiple_of(8) {
            return packing.expand(palette, data, target.pixels);
        }
        let rows = target.pixels.chunks_exact_mut(width);
        for (packed, row) in data.chunks_exact(stride).zip(rows) {
            packing.expand(palette, packed, row)?;
        }
        Ok(())
    }

    async fn read_data(
        &mut self,
        input: &mut impl PayloadRead,
        stream: usize,
        length: usize,
    ) -> Result<&[u8], VncError> {
        let target = self.scratch.filtered.writable(length)?;
        if length < 12 {
            input.read_exact(target).await?;
            return Ok(target);
        }
        let data = input.tight_block(&mut self.scratch.payload).await?;
        let mut reader = self.streams[stream].reader(data)?;
        reader.read_exact(target)?;
        reader.finish()?;
        Ok(target)
    }

    fn gradient(target: Raster<'_>, samples: &[[u8; 3]]) {
        let [width, _] = target.size.dimensions();
        let (first, rest) = target.pixels.split_at_mut(width);
        let (top, samples) = samples.split_at(width);
        let mut left = [0u8; 3];
        for (pixel, delta) in first.iter_mut().zip(top) {
            left = std::array::from_fn(|i| left[i].wrapping_add(delta[i]));
            *pixel = left.into();
        }
        let mut previous = first;
        let rows = rest.chunks_exact_mut(width);
        for (row, output) in samples.chunks_exact(width).zip(rows) {
            let mut left = [0; 3];
            let mut corner = [0; 4];
            let neighbors = previous.iter().zip(row);
            for ((above, delta), pixel) in neighbors.zip(output.iter_mut()) {
                left = Self::predict(left, corner, above.0, *delta);
                corner = above.0;
                *pixel = left.into();
            }
            previous = output;
        }
    }

    fn predict(left: [u8; 3], corner: [u8; 4], above: [u8; 4], delta: [u8; 3]) -> [u8; 3] {
        std::array::from_fn(|i| {
            let slope = i16::from(above[i]) - i16::from(corner[i]);
            let prediction = (i16::from(left[i]) + slope).clamp(0, 255);
            (prediction as u8).wrapping_add(delta[i])
        })
    }
}
