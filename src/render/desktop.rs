use egui::emath::RectTransform;
use egui::{Pos2, Rect, Vec2};
use fast_image_resize::images::{CroppedImageMut, Image, ImageRef};
use fast_image_resize::{Filter, FilterType, PixelType, ResizeAlg, ResizeOptions};

use super::Canvas;
use crate::frame::{Damage, Frame};

pub(crate) struct Desktop {
    pub(super) transform: RectTransform,
    frame: Frame,
}

impl Desktop {
    pub(crate) fn fit(frame: Frame, window: [u32; 2]) -> Self {
        let source = Vec2::from(frame.size.dimensions().map(|n| n as f32));
        let screen = Vec2::from(window.map(|n| n as f32));
        let fit = source * (screen / source).min_elem();
        let view = Rect::from_center_size((screen * 0.5).to_pos2(), fit).round();
        let remote = Rect::from_min_size(Pos2::ZERO, source);
        let transform = RectTransform::from_to(remote, view);
        Self { transform, frame }
    }

    pub(crate) fn pointer_transform(&self, density: f32) -> RectTransform {
        let points = *self.transform.to() / density;
        RectTransform::from_to(points, *self.transform.from())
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
            let [w, h] = region.size.dimensions();
            let source = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w as f32, h as f32));
            let bounds = self.transform.transform_rect(source).expand(pad);
            changed.include(bounds.intersect(visible));
        }
    }

    pub(super) fn paint(&self, canvas: &mut Canvas<'_>, clip: Rect) {
        let dest = self.transform.to().intersect(clip);
        if !dest.is_positive() {
            return;
        }
        if self.transform.scale() != Vec2::splat(1.0) {
            return self.resize(canvas, dest);
        }
        let [w, _] = self.frame.size.dimensions();
        let offset = dest.min - self.transform.to().min;
        let first = offset.y as usize * w + offset.x as usize;
        let input = &self.frame.pixels[first..];
        let width = dest.width() as usize;
        let rows = canvas.rows(dest).zip(input.chunks(w));
        for (out, row) in rows {
            let pixels = out.iter_mut().zip(&row[..width]);
            pixels.for_each(|(dest, pixel)| *dest = u32::from_be_bytes(pixel.0) >> 8);
        }
    }

    fn resize(&self, canvas: &mut Canvas<'_>, dest: Rect) {
        let [w, h] = self.frame.size.dimensions();
        let kind = PixelType::U8x4;
        let data = bytemuck::cast_slice(self.frame.pixels.as_slice());
        let input = ImageRef::new(w as u32, h as u32, data, kind).expect("desktop pixels");
        let [cw, ch] = canvas.size;
        let data = bytemuck::cast_slice_mut(canvas.pixels);
        let mut output = Image::from_slice_u8(cw, ch, data, kind).expect("window pixels");
        let [x, y] = [dest.min.x as u32, dest.min.y as u32];
        let width = dest.width() as u32;
        let height = dest.height() as u32;
        let region = CroppedImageMut::new(&mut output, x, y, width, height);
        let mut region = region.expect("clipped destination");
        let options = self.sampling(dest);
        let result = canvas.resizer.resize(&input, &mut region, &options);
        result.expect("valid desktop scale");
        for row in canvas.rows(dest) {
            row.iter_mut().for_each(|p| *p = u32::from_be(*p) >> 8);
        }
    }

    fn algorithm(&self) -> ResizeAlg {
        let scale = self.transform.scale();
        if scale.min_elem() < 0.5 {
            let coverage = |x: f64| {
                let right = 0.5 + f64::EPSILON.sqrt();
                f64::from(right - 1.0 < x && x <= right)
            };
            let filter = Filter::new("Area", coverage, 0.5).unwrap();
            return ResizeAlg::Convolution(FilterType::Custom(filter));
        }
        if scale == scale.round() {
            return ResizeAlg::Nearest;
        }
        const PRECISION: f64 = (1 << 14) as f64;
        let linear = |x: f64| ((1.0 - x.abs()).max(0.0) * PRECISION).round_ties_even();
        let filter = Filter::new("Fixed bilinear", linear, 1.0).unwrap();
        ResizeAlg::Interpolation(FilterType::Custom(filter))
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
