use emath::{Pos2, Rect, RectTransform, Vec2};

use super::{Canvas, Scaler};
use crate::frame::{Frame, Pixel};

pub(crate) struct Desktop {
    pub(crate) transform: RectTransform,
    pub(super) frame: Frame,
}

impl Desktop {
    const RED_BLUE: u32 = 0x00ff_00ff;
    const GREEN: u32 = 0xff00;

    pub(crate) fn fit(frame: Frame, window: [u32; 2]) -> Option<Self> {
        if window.contains(&0) {
            return None;
        }
        let source = Vec2::from(frame.size.dimensions().map(|n| n as f32));
        let screen = Vec2::from(window.map(|n| n as f32));
        let scale = (screen / source).min_elem();
        let fit = (source * scale).round().max(Vec2::splat(1.0));
        let origin = ((screen - fit) * 0.5).round().to_pos2();
        let view = Rect::from_min_size(origin, fit);
        let remote = Rect::from_min_size(Pos2::ZERO, source);
        let transform = RectTransform::from_to(remote, view);
        Some(Self { transform, frame })
    }

    pub(super) fn damage(&self, screen: Rect) -> impl Iterator<Item = Rect> {
        let visible = self.transform.to().intersect(screen);
        let scale = self.transform.scale();
        let pad = if scale.max_elem() <= 1.0 || scale == scale.round() {
            0.0
        } else {
            scale.max_elem().ceil()
        };
        self.frame.damage.regions.iter().map(move |region| {
            let [x, y] = region.origin.map(f32::from);
            let size = region.size.dimensions().map(|n| n as f32);
            let source = Rect::from_min_size(Pos2::new(x, y), size.into());
            let bounds = self.transform.transform_rect(source).expand(pad);
            bounds.intersect(visible)
        })
    }

    pub(super) fn paint(&self, canvas: &mut Canvas<'_>, clip: Rect, scaler: &mut Scaler) {
        let dest = self.transform.to().intersect(clip);
        if !dest.is_positive() {
            return;
        }
        let scale = self.transform.scale();
        let step = if scale == Vec2::splat(1.0) {
            1
        } else if scale == Vec2::splat(0.5) {
            2
        } else {
            return scaler.paint(self, canvas, dest);
        };
        let [stride, _] = self.frame.size.dimensions();
        let offset = dest.min - self.transform.to().min;
        let first = (offset.y as usize * stride + offset.x as usize) * step;
        let input = &self.frame.pixels[first..];
        let width = dest.width() as usize * step;
        let lines = canvas.rows(dest).zip(input.chunks(stride * step));
        for (out, src) in lines {
            if step == 2 {
                let bottom = &src[stride..stride + width];
                Self::downsample(out, &src[..width], bottom);
                continue;
            }
            for (dst, pixel) in out.iter_mut().zip(src) {
                let rgba = u32::from_le_bytes(pixel.0);
                let red_blue = rgba.rotate_left(16) & Self::RED_BLUE;
                *dst = red_blue | (rgba & Self::GREEN);
            }
        }
    }

    fn downsample(out: &mut [u32], top: &[Pixel], bottom: &[Pixel]) {
        let pairs = top.as_chunks::<2>().0.iter().zip(bottom.as_chunks::<2>().0);
        for (dst, ([a, b], [c, d])) in out.iter_mut().zip(pairs) {
            let [a, b, c, d] = [a, b, c, d].map(|p| u32::from_le_bytes(p.0));
            let average = |mask: u32, bias: u32| {
                let upper = (a & mask) + (b & mask);
                let lower = (c & mask) + (d & mask);
                ((upper + lower + bias) >> 2) & mask
            };
            let red_blue = average(Self::RED_BLUE, 0x0002_0002);
            let green = average(Self::GREEN, 0x0200);
            *dst = red_blue.rotate_left(16) | green;
        }
    }
}
