use std::io::{self, Read};

use flate2::{Decompress, FlushDecompress};
use zstd_safe::{
    DCtx, DParameter, InBuffer, OutBuffer, ResetDirective, find_frame_compressed_size,
};

use crate::rfb::framebuffer::Raster;
use crate::rfb::protocol::Compression;
use crate::rfb::{RfbResult, VncError};

pub(super) enum Inflater {
    New(Compression),
    Zlib(Decompress),
    Zstd(DCtx<'static>),
}

impl Inflater {
    pub(super) fn reset(&mut self) -> io::Result<()> {
        match self {
            Self::New(_) => {}
            Self::Zlib(z) => z.reset(true),
            Self::Zstd(z) => {
                let reset = z.reset(ResetDirective::SessionOnly);
                reset.map_err(Self::invalid)?;
            }
        }
        Ok(())
    }

    fn invalid(code: usize) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, zstd_safe::get_error_name(code))
    }

    pub(super) fn reader<'a>(&'a mut self, input: &'a [u8]) -> io::Result<Block<'a>> {
        if let Self::New(codec) = self {
            *self = match codec {
                Compression::Zlib => Self::Zlib(Decompress::new(true)),
                Compression::Zstd => Self::Zstd(Self::context()?),
            };
        }
        Ok(Block {
            stream: self,
            input,
        })
    }

    fn context() -> io::Result<DCtx<'static>> {
        let mut context = DCtx::try_create().ok_or(io::ErrorKind::OutOfMemory)?;
        let limit = DParameter::WindowLogMax(23);
        context.set_parameter(limit).map_err(Self::invalid)?;
        Ok(context)
    }

    fn inflate(&mut self, input: &[u8], output: &mut [u8]) -> io::Result<(usize, usize)> {
        match self {
            Self::New(_) => unreachable!(),
            Self::Zlib(z) => {
                let before_in = z.total_in();
                let before_out = z.total_out();
                z.decompress(input, output, FlushDecompress::None)?;
                let consumed = (z.total_in() - before_in) as usize;
                let produced = (z.total_out() - before_out) as usize;
                Ok((consumed, produced))
            }
            Self::Zstd(z) => {
                let mut src = InBuffer::around(input);
                let mut dst = OutBuffer::around(output);
                let result = z.decompress_stream(&mut dst, &mut src);
                result.map_err(Self::invalid)?;
                Ok((src.pos(), dst.pos()))
            }
        }
    }
}

pub(super) struct Block<'a> {
    stream: &'a mut Inflater,
    input: &'a [u8],
}

impl Block<'_> {
    pub(super) fn finish(mut self) -> io::Result<()> {
        let extra = self.read(&mut [0])?;
        if extra != 0 || !self.input.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

impl Read for Block<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            let (consumed, produced) = self.stream.inflate(self.input, output)?;
            self.input = &self.input[consumed..];
            if produced != 0 || consumed == 0 {
                return Ok(produced);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ZstdFrame(Option<DCtx<'static>>);

impl ZstdFrame {
    fn decompress(&mut self, data: &[u8], output: &mut [u8]) -> RfbResult<()> {
        let size = find_frame_compressed_size(data).map_err(Inflater::invalid)?;
        if size != data.len() {
            return Err(VncError::InvalidImageData);
        }
        let codec = match &mut self.0 {
            Some(codec) => codec,
            None => self.0.insert(Inflater::context()?),
        };
        let written = codec.decompress(output, data).map_err(Inflater::invalid)?;
        if written != output.len() {
            return Err(VncError::InvalidImageData);
        }
        Ok(())
    }

    pub(super) fn planar(
        &mut self,
        data: &[u8],
        planes: &mut [u8],
        target: Raster<'_>,
    ) -> RfbResult<()> {
        self.decompress(data, planes)?;
        let count = target.pixels.len();
        let (green, chroma) = planes.split_at(count);
        let (red, blue) = chroma.split_at(count);
        let (mut g, mut r, mut b) = (0u8, 0u8, 0u8);
        for (i, pixel) in target.pixels.iter_mut().enumerate() {
            g = g.wrapping_add(green[i]);
            r = r.wrapping_add(red[i]);
            b = b.wrapping_add(blue[i]);
            *pixel = [r.wrapping_add(g), g, b.wrapping_add(g)].into();
        }
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::rfb) struct Envelope {
    codec: ZstdFrame,
    buffer: super::Buffer,
}

impl Envelope {
    pub fn unpack<'a>(&'a mut self, data: &'a [u8]) -> RfbResult<&'a [u8]> {
        if data.first() == Some(&0) {
            return Ok(data);
        }
        let size = zstd_safe::get_frame_content_size(data)
            .ok()
            .flatten()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(VncError::InvalidImageData)?;
        let output = self.buffer.writable(size)?;
        self.codec.decompress(data, output)?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_accept_only_one_complete_frame() {
        let mut envelope = Envelope::default();
        let data = [0u8; 2048];
        let raw = envelope.unpack(&data).unwrap();
        assert_eq!(raw.as_ptr(), data.as_ptr());
        let mut encoded = [0; 128];
        let size = zstd_safe::compress(&mut encoded[..], &data, 3).unwrap();
        let packed = &encoded[..size];
        assert_eq!(envelope.unpack(packed).unwrap(), data);
        assert!(envelope.unpack(&packed[..size - 1]).is_err());
        assert!(envelope.unpack(&encoded[..size + 1]).is_err());
        assert_eq!(envelope.unpack(packed).unwrap(), data);
    }
}
