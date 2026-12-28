use std::num::NonZeroU16;

use super::Region;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ImageSize([NonZeroU16; 2]);

impl ImageSize {
    pub fn new(width: u16, height: u16) -> Option<Self> {
        Some(Self([NonZeroU16::new(width)?, NonZeroU16::new(height)?]))
    }

    pub fn dimensions(self) -> [usize; 2] {
        self.0.map(|axis| usize::from(axis.get()))
    }

    pub fn area(self) -> usize {
        let [width, height] = self.dimensions();
        width * height
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Rect {
    pub origin: [u16; 2],
    pub size: ImageSize,
}

impl From<ImageSize> for Rect {
    fn from(size: ImageSize) -> Self {
        Self {
            origin: [0; 2],
            size,
        }
    }
}

impl Rect {
    pub fn within(origin: [u16; 2], size: ImageSize, screen: ImageSize) -> Option<Self> {
        let rect = Self { origin, size };
        Self::from(screen).covers(rect).then_some(rect)
    }

    pub fn offset(self, stride: usize) -> usize {
        let [x, y] = self.origin.map(usize::from);
        y * stride + x
    }

    pub fn covers(self, other: Self) -> bool {
        let [x, y] = self.origin;
        let [left, top] = other.origin;
        if left < x || top < y {
            return false;
        }
        let [width, height] = self.size.dimensions();
        let [w, h] = other.size.dimensions();
        usize::from(left - x) + w <= width && usize::from(top - y) + h <= height
    }
}

impl Region for Rect {
    fn join(self, other: Self) -> (Self, f32) {
        let origin = std::array::from_fn(|i| self.origin[i].min(other.origin[i]));
        let extent = std::array::from_fn(|i| {
            let end = self.origin[i] + self.size.0[i].get();
            let right = other.origin[i] + other.size.0[i].get();
            NonZeroU16::new(end.max(right) - origin[i]).unwrap()
        });
        let size = ImageSize(extent);
        let separate = self.size.area() + other.size.area();
        let cost = size.area() as f32 - separate as f32;
        (Self { origin, size }, cost)
    }
}
