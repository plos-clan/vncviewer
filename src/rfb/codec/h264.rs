use std::collections::VecDeque;

use h264_reader::nal::sps::{FrameMbsFlags, SeqParamSetId, SeqParameterSet};
use h264_reader::nal::{Nal, RefNal};
use h264_reader::rbsp::BitRead;
use memchr::memmem;
use openh264::{decoder::Decoder, formats::YUVSource};
use yuv::{YuvPlanarImage as Planes, YuvRange, YuvStandardMatrix, yuv420_to_rgba};

use crate::frame::{Pixel, Raster, Rect};
use crate::rfb::framebuffer::Framebuffer;
use crate::rfb::memory::BUFFER_BYTES;
use crate::rfb::protocol::{VideoPacket, VideoReset};
use crate::rfb::{RfbResult, VncError};

#[derive(Clone, Copy)]
struct Color {
    range: YuvRange,
    matrix: YuvStandardMatrix,
}

impl Color {
    fn sequence(nal: &[u8]) -> RfbResult<(usize, Self)> {
        let end = nal
            .iter()
            .rposition(|&b| b != 0)
            .ok_or(VncError::InvalidImageData)?;
        let unit = RefNal::new(&nal[..=end], &[], true);
        let parsed = SeqParameterSet::from_bits(unit.rbsp_bits());
        let sps = parsed.map_err(|_| VncError::InvalidImageData)?;
        let columns = u64::from(sps.pic_width_in_mbs_minus1) + 1;
        let rows = u64::from(sps.pic_height_in_map_units_minus1) + 1;
        let fields = match sps.frame_mbs_flags {
            FrameMbsFlags::Frames => 1,
            FrameMbsFlags::Fields { .. } => 2,
        };
        let blocks = columns.saturating_mul(rows * fields);
        let limit = (BUFFER_BYTES / (16 * 16 * size_of::<Pixel>())) as u64;
        if blocks > limit {
            return Err(VncError::VideoSize { blocks, limit });
        }
        let id = usize::from(sps.id().id());
        let signal = sps
            .vui_parameters
            .and_then(|vui| vui.video_signal_type)
            .unwrap_or_default();
        let range = if signal.video_full_range_flag {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        let coefficients = signal
            .colour_description
            .map(|color| color.matrix_coefficients);
        let matrix = match coefficients {
            Some(1) => YuvStandardMatrix::Bt709,
            Some(4) => YuvStandardMatrix::Fcc,
            Some(7) => YuvStandardMatrix::Smpte240,
            Some(9) => YuvStandardMatrix::Bt2020,
            _ => YuvStandardMatrix::Bt601,
        };
        Ok((id, Self { range, matrix }))
    }

    fn convert(self, source: impl YUVSource, target: Raster<'_>) -> RfbResult<()> {
        let [width, height] = target.size.dimensions();
        let (w, h) = source.dimensions();
        if w < width || h < height {
            return Err(VncError::InvalidImageData);
        }
        let (y, u, v) = source.strides();
        let chroma = height.div_ceil(2);
        let y_plane = source.y().get(..y * height);
        let u_plane = source.u().get(..u * chroma);
        let v_plane = source.v().get(..v * chroma);
        let planes = Planes {
            width: width as u32,
            height: height as u32,
            y_plane: y_plane.ok_or(VncError::InvalidImageData)?,
            u_plane: u_plane.ok_or(VncError::InvalidImageData)?,
            v_plane: v_plane.ok_or(VncError::InvalidImageData)?,
            y_stride: y as u32,
            u_stride: u as u32,
            v_stride: v as u32,
        };
        let rgba = bytemuck::cast_slice_mut(target.pixels);
        yuv420_to_rgba(&planes, rgba, width as u32 * 4, self.range, self.matrix)
            .map_err(|_| VncError::InvalidImageData)
    }
}

struct Parameters {
    sequences: [Option<Color>; 32],
    pictures: [Option<SeqParamSetId>; 256],
}

impl Parameters {
    fn update(&mut self, kind: u8, nal: &[u8]) -> RfbResult<()> {
        match kind {
            7 => {
                let (id, value) = Color::sequence(nal)?;
                self.sequences[id] = Some(value);
            }
            8 => self.picture(RefNal::new(nal, &[], true))?,
            _ => {}
        }
        Ok(())
    }

    fn picture(&mut self, unit: RefNal<'_>) -> RfbResult<()> {
        let mut bits = unit.rbsp_bits();
        let picture = bits.read_ue("pic_parameter_set_id")?;
        let sequence = bits.read_ue("seq_parameter_set_id")?;
        let Ok(sequence) = SeqParamSetId::from_u32(sequence) else {
            return Err(VncError::InvalidImageData);
        };
        let slot = self
            .pictures
            .get_mut(picture as usize)
            .ok_or(VncError::InvalidImageData)?;
        *slot = Some(sequence);
        Ok(())
    }

    fn slice(&self, unit: RefNal<'_>) -> RfbResult<Color> {
        let mut bits = unit.rbsp_bits();
        bits.read_ue("first_mb_in_slice")?;
        bits.read_ue("slice_type")?;
        let picture = bits.read_ue("pic_parameter_set_id")? as usize;
        let Some(Some(id)) = self.pictures.get(picture) else {
            return Err(VncError::InvalidImageData);
        };
        self.sequences[usize::from(id.id())].ok_or(VncError::InvalidImageData)
    }
}

struct Stream {
    rect: Rect,
    codec: Decoder,
    parameters: Parameters,
}

impl Stream {
    fn new(rect: Rect) -> RfbResult<Self> {
        let parameters = Parameters {
            sequences: [None; 32],
            pictures: [None; 256],
        };
        let codec = Decoder::new()?;
        Ok(Self {
            rect,
            codec,
            parameters,
        })
    }

    fn decode(&mut self, data: &[u8], desktop: &mut Framebuffer) -> RfbResult<()> {
        let mut starts = memmem::find_iter(data, &[0, 0, 1]).peekable();
        let mut picture = 0;
        let mut prefix = None;
        let mut color = None;
        while let Some(start) = starts.next() {
            let end = starts.peek().copied().unwrap_or(data.len());
            let nal = &data[start + 3..end];
            let kind = nal.first().ok_or(VncError::InvalidImageData)? & 31;
            if (6..=9).contains(&kind) && color.is_some() {
                prefix.get_or_insert(start);
            }
            if !matches!(kind, 1 | 5) {
                self.parameters.update(kind, nal)?;
                continue;
            }
            let first = nal.get(1).ok_or(VncError::InvalidImageData)? & 0x80 != 0;
            if color.is_some() && !first {
                continue;
            }
            if color.is_some() {
                let boundary = prefix.take().unwrap_or(start);
                self.codec.decode(&data[picture..boundary])?;
                picture = boundary;
            }
            color = Some(self.parameters.slice(RefNal::new(nal, &[], true))?);
        }
        let frame = self.codec.decode(&data[picture..])?;
        let Some(color) = color else { return Ok(()) };
        let frame = frame.ok_or(VncError::InvalidImageData)?;
        color.convert(frame, desktop.raster(self.rect)?)
    }
}

#[derive(Default)]
pub(super) struct Video {
    streams: VecDeque<Box<Stream>>,
}

impl Video {
    pub(super) fn reset(&mut self) {
        self.streams.clear();
    }

    pub(super) fn picture(
        &mut self,
        desktop: &mut Framebuffer,
        packet: VideoPacket,
        data: &[u8],
    ) -> RfbResult<()> {
        let VideoPacket { rect, reset, .. } = packet;
        if reset == VideoReset::All {
            self.reset();
        }
        if data.is_empty() {
            self.streams.retain(|stream| stream.rect != rect);
            return Ok(());
        }
        let recent = self.streams.back().is_some_and(|s| s.rect == rect);
        if !recent || reset == VideoReset::Region {
            self.select(rect, reset)?;
        }
        let stream = self.streams.back_mut().unwrap();
        let result = stream.decode(data, desktop);
        if result.is_err() {
            self.streams.pop_back();
        }
        result
    }

    fn select(&mut self, rect: Rect, reset: VideoReset) -> RfbResult<()> {
        const MAX_STREAMS: usize = 64;
        let index = self.streams.iter().rposition(|s| s.rect == rect);
        let cached = index.and_then(|i| self.streams.remove(i));
        let stream = match cached {
            Some(stream) if reset == VideoReset::None => stream,
            _ => Box::new(Stream::new(rect)?),
        };
        let mut pixels = rect.size.area();
        let recent = self.streams.iter().rev().take(MAX_STREAMS - 1);
        let keep = recent
            .take_while(|old| {
                pixels = pixels.saturating_add(old.rect.size.area());
                pixels <= BUFFER_BYTES / size_of::<Pixel>()
            })
            .count();
        self.streams.drain(..self.streams.len() - keep);
        self.streams.push_back(stream);
        Ok(())
    }
}
