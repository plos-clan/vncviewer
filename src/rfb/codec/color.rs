use crate::frame::Pixel;
use crate::rfb::{RfbResult, VncError};

impl From<[u8; 3]> for Pixel {
    fn from([r, g, b]: [u8; 3]) -> Self {
        Self([r, g, b, 255])
    }
}

#[derive(Clone, Copy)]
pub(super) enum Packing {
    Bit = 1,
    Pair = 2,
    Nibble = 4,
    Byte = 8,
}

impl Packing {
    pub(super) fn row_bytes(self, width: usize) -> usize {
        (width * self as usize).div_ceil(8)
    }

    pub(super) fn expand(
        self,
        palette: &[Pixel],
        input: &[u8],
        target: &mut [Pixel],
    ) -> RfbResult<()> {
        if let Self::Bit = self {
            let &[off, on] = palette else {
                return Err(VncError::InvalidImageData);
            };
            let pair = [off, on];
            let masks = [128, 64, 32, 16, 8, 4, 2, 1];
            let expand = |byte: u8| masks.map(|mask| pair[usize::from(byte & mask != 0)]);
            let (groups, tail) = target.as_chunks_mut::<8>();
            let (bytes, padding) = input.split_at(groups.len());
            for (&byte, group) in bytes.iter().zip(groups) {
                *group = expand(byte);
            }
            if let Some(&byte) = padding.first() {
                tail.copy_from_slice(&expand(byte)[..tail.len()]);
            }
            return Ok(());
        }
        let lookup = |index: u8| {
            palette
                .get(usize::from(index))
                .copied()
                .ok_or(VncError::InvalidImageData)
        };
        if let Self::Byte = self {
            for (&index, pixel) in input.iter().zip(target) {
                *pixel = lookup(index)?;
            }
            return Ok(());
        }
        let bits = self as u8;
        let per_byte = usize::from(8 / bits);
        for (&byte, group) in input.iter().zip(target.chunks_mut(per_byte)) {
            let mut indices = byte;
            for pixel in group {
                *pixel = lookup(indices >> (8 - bits))?;
                indices <<= bits;
            }
        }
        Ok(())
    }
}
