use bytemuck::allocation::try_zeroed_vec;
use std::num::NonZeroU16;

use tokio::io::AsyncReadExt;

use crate::frame::{ImageSize, Pixel, Rect};
use crate::rfb::memory::{BUFFER_BYTES, METADATA_BYTES, TextRead};
use crate::rfb::{RfbResult, VncError};

impl Rect {
    pub(in crate::rfb) fn within(
        origin: [u16; 2],
        size: ImageSize,
        screen: ImageSize,
    ) -> RfbResult<Self> {
        let [x, y] = origin.map(usize::from);
        let [w, h] = size.dimensions();
        let [width, height] = screen.dimensions();
        if x + w > width || y + h > height {
            return Err(VncError::InvalidImageData);
        }
        Ok(Self { origin, size })
    }
}

impl ImageSize {
    pub(super) async fn server_init(stream: &mut impl TextRead) -> RfbResult<Self> {
        let width = stream.read_u16().await?;
        let height = stream.read_u16().await?;
        let screen = Self::new(width, height)?;
        stream.read_exact(&mut [0; 16]).await?;
        let name = stream.read_text(METADATA_BYTES).await?;
        tracing::info!("VNC connected: {name}");
        Ok(screen)
    }

    pub(in crate::rfb) fn new(width: u16, height: u16) -> RfbResult<Self> {
        let width = NonZeroU16::new(width).ok_or(VncError::InvalidImageData)?;
        let height = NonZeroU16::new(height).ok_or(VncError::InvalidImageData)?;
        let size = Self([width, height]);
        if size.area() > BUFFER_BYTES / size_of::<Pixel>() {
            return Err(VncError::ResourceLimit);
        }
        Ok(size)
    }

    pub(in crate::rfb) fn pixels(self) -> RfbResult<Vec<Pixel>> {
        try_zeroed_vec(self.area()).map_err(|_| VncError::ResourceLimit)
    }
}
