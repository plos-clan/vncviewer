use emath::{Pos2, Rect, RectTransform, Vec2};
use fast_image_resize::images::{CroppedImageMut, Image, ImageRef};
use fast_image_resize::{Filter, FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use super::Canvas;
use crate::frame::{Damage, Frame, Pixel};

pub(crate) struct Desktop {
    pub(crate) transform: RectTransform,
    frame: Frame,
}

impl Desktop {
    pub(crate) fn fit(frame: Frame, window: [u32; 2]) -> Self {
        let source = Vec2::from(frame.size.dimensions().map(|n| n as f32));
        let screen = Vec2::from(window.map(|n| n as f32));
        let scale = (screen / source).min_elem();
        let fit = (source * scale).round().max(Vec2::splat(1.0));
        let origin = ((screen - fit) * 0.5).round().to_pos2();
        let view = Rect::from_min_size(origin, fit);
        let remote = Rect::from_min_size(Pos2::ZERO, source);
        let transform = RectTransform::from_to(remote, view);
        Self { transform, frame }
    }

    pub(super) fn damage(&self, changed: &mut Damage<Rect>, screen: Rect) {
        let visible = self.transform.to().intersect(screen);
        let scale = self.transform.scale();
        let pad = if scale == Vec2::splat(1.0) {
            0.0
        } else {
            scale.max_elem().ceil().max(1.0)
        };
        for region in &self.frame.damage.regions {
            let [x, y] = region.origin.map(f32::from);
            let size = region.size.dimensions().map(|n| n as f32);
            let source = Rect::from_min_size(Pos2::new(x, y), size.into());
            let bounds = self.transform.transform_rect(source).expand(pad);
            changed.include(bounds.intersect(visible));
        }
    }

    pub(super) fn paint(&self, canvas: &mut Canvas<'_>, clip: Rect, fir: &mut Resizer) {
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
            return self.resize(canvas, dest, fir);
        };
        let [stride, _] = self.frame.size.dimensions();
        let offset = dest.min - self.transform.to().min;
        let first = (offset.y as usize * stride + offset.x as usize) * step;
        let input = &self.frame.pixels[first..];
        let width = dest.width() as usize * step;
        for (out, src) in canvas.rows(dest).zip(input.chunks(stride * step)) {
            let row = &src[..width];
            if step == 2 {
                let bottom = &src[stride..stride + width];
                Self::downsample(out, row, bottom);
            } else {
                let pixels = out.iter_mut().zip(row);
                pixels.for_each(|(dst, pixel)| *dst = u32::from_be_bytes(pixel.0) >> 8);
            }
        }
    }

    fn downsample(out: &mut [u32], top: &[Pixel], bottom: &[Pixel]) {
        let pairs = top.as_chunks::<2>().0.iter().zip(bottom.as_chunks::<2>().0);
        for (dst, ([a, b], [c, d])) in out.iter_mut().zip(pairs) {
            let average = |i: usize| {
                let upper = u16::from(a.0[i]) + u16::from(b.0[i]);
                let lower = u16::from(c.0[i]) + u16::from(d.0[i]);
                ((upper + lower + 2) / 4) as u8
            };
            *dst = u32::from_be_bytes([0, average(0), average(1), average(2)]);
        }
    }

    fn resize(&self, canvas: &mut Canvas<'_>, dest: Rect, scaler: &mut Resizer) {
        let [w, h] = self.frame.size.dimensions().map(|n| n as u32);
        let kind = PixelType::U8x4;
        let data = bytemuck::cast_slice(self.frame.pixels.as_slice());
        let input = ImageRef::new(w, h, data, kind).expect("desktop pixels");
        let cw = canvas.bounds.width() as u32;
        let ch = canvas.bounds.height() as u32;
        let data = bytemuck::cast_slice_mut(canvas.pixels);
        let mut output = Image::from_slice_u8(cw, ch, data, kind).expect("window pixels");
        let [x, y] = [dest.min.x as u32, dest.min.y as u32];
        let width = dest.width() as u32;
        let height = dest.height() as u32;
        let region = CroppedImageMut::new(&mut output, x, y, width, height);
        let mut region = region.expect("clipped destination");
        let options = self.sampling(dest);
        let result = scaler.resize(&input, &mut region, &options);
        result.expect("valid desktop scale");
        for row in canvas.rows(dest) {
            row.iter_mut().for_each(|p| *p = u32::from_be(*p) >> 8);
        }
    }

    fn algorithm(&self) -> ResizeAlg {
        let scale = self.transform.scale();
        if scale.min_elem() < 0.5 {
            return ResizeAlg::Convolution(FilterType::Hamming);
        }
        if scale == scale.round() {
            return ResizeAlg::Nearest;
        }
        const PRECISION: f64 = (1 << 14) as f64;
        let linear = |x: f64| ((1.0 - x.abs()).max(0.0) * PRECISION).round_ties_even();
        let filter = Filter::new("Fixed bilinear", linear, 1.0).unwrap();
        ResizeAlg::Convolution(FilterType::Custom(filter))
    }

    fn sampling(&self, dest: Rect) -> ResizeOptions {
        let [w, h] = self.frame.size.dimensions();
        let view = self.transform.to();
        let offset = dest.min - view.min;
        let axis = |p: f32, len: f32, view: f32, dim: usize| {
            let ratio = dim as f64 / f64::from(view);
            let start = f64::from(p) * ratio;
            let end = (f64::from(p + len) * ratio).min(dim as f64);
            (start, end - start)
        };
        let (left, width) = axis(offset.x, dest.width(), view.width(), w);
        let (top, height) = axis(offset.y, dest.height(), view.height(), h);
        ResizeOptions::new()
            .resize_alg(self.algorithm())
            .use_alpha(false)
            .crop(left, top, width, height)
    }
}
