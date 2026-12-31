mod damage;
mod geometry;
mod raster;

use std::sync::Arc;

pub(crate) use damage::{Damage, Region, Regions};
pub(crate) use geometry::{ImageSize, Rect};
pub(crate) use raster::Raster;

#[derive(Debug, Clone, Copy, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C, align(4))]
pub(crate) struct Pixel(pub(crate) [u8; 4]);

impl From<[u8; 3]> for Pixel {
    fn from([r, g, b]: [u8; 3]) -> Self {
        Self([r, g, b, 255])
    }
}

pub(crate) struct Frame {
    pub(crate) size: ImageSize,
    pub(crate) pixels: Arc<Vec<Pixel>>,
    pub(crate) damage: Damage<Rect>,
}

impl Frame {
    pub(crate) fn snapshot(&mut self) -> Self {
        Self {
            size: self.size,
            pixels: self.pixels.clone(),
            damage: std::mem::take(&mut self.damage),
        }
    }
}
