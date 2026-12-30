mod desktop;
mod scale;

use std::num::NonZeroU32;
use std::sync::Arc;

use emath::{Pos2, Rect, Vec2};
use smallvec::SmallVec;
use softbuffer::{Context, SoftBufferError, Surface};
#[cfg(target_os = "linux")]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::frame::{Damage, Region};
pub(crate) use desktop::Desktop;
use scale::Scaler;

pub(crate) struct Canvas<'a> {
    pixels: &'a mut [u32],
    pub(crate) bounds: Rect,
}

impl Canvas<'_> {
    fn band(&mut self, rect: Rect) -> (usize, &mut [u32]) {
        let offset = rect.min - self.bounds.min;
        let stride = self.bounds.width() as usize;
        let start = offset.y as usize * stride + offset.x as usize;
        let height = rect.height() as usize;
        let length = (height - 1) * stride + rect.width() as usize;
        (stride, &mut self.pixels[start..start + length])
    }

    pub(crate) fn rows(&mut self, rect: Rect) -> impl Iterator<Item = &mut [u32]> {
        let (stride, pixels) = self.band(rect);
        let width = rect.width() as usize;
        pixels.chunks_mut(stride).map(move |row| &mut row[..width])
    }
}

impl Region for emath::Rect {
    fn join(self, other: Self) -> (Self, f32) {
        let union = self.union(other);
        let cost = union.area() - self.area() - other.area();
        (union, cost)
    }
}

struct Layers {
    screen: Rect,
    desktop: Rect,
    overlay: Rect,
    changed: Damage<Rect>,
}

impl Layers {
    fn include(&mut self, bounds: Rect) {
        if bounds.is_positive() {
            let pixels = Rect::from_min_max(bounds.min.floor(), bounds.max.ceil());
            self.changed.add(pixels);
        }
    }

    fn repair(&self, last: Option<&Self>, age: u8) -> Damage<Rect> {
        if age == 1 && last.is_some() {
            return self.changed.clone();
        }
        let Some(previous) = last.filter(|_| age == 2) else {
            return Damage::from(self.screen);
        };
        let mut repair = self.changed.clone();
        for &region in &previous.changed.regions {
            repair.add(region);
        }
        repair
    }

    fn exposed(&self, _window: &Window) -> SmallVec<[softbuffer::Rect; 8]> {
        let mut regions = self.changed.regions.as_slice();
        if regions.is_empty() {
            regions = std::slice::from_ref(&self.screen);
        }
        #[cfg(target_os = "linux")]
        let bounds;
        #[cfg(target_os = "linux")]
        if regions.len() > 1
            && let Ok(handle) = _window.window_handle()
            && matches!(
                handle.as_raw(),
                RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
            )
        {
            bounds = regions.iter().copied().reduce(Rect::union).unwrap();
            regions = std::slice::from_ref(&bounds);
        }
        regions
            .iter()
            .map(|rect| softbuffer::Rect {
                x: rect.min.x as u32,
                y: rect.min.y as u32,
                width: NonZeroU32::new(rect.width() as u32).unwrap(),
                height: NonZeroU32::new(rect.height() as u32).unwrap(),
            })
            .collect()
    }
}

pub(crate) struct Overlay {
    bounds: Rect,
    pixels: Vec<u32>,
    pub(crate) changed: bool,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            bounds: Rect::NOTHING,
            pixels: Vec::new(),
            changed: false,
        }
    }
}

impl Overlay {
    pub(crate) fn clear(&mut self, visible: Rect) -> Option<Canvas<'_>> {
        self.changed = true;
        self.pixels.clear();
        if !visible.is_positive() {
            self.bounds = Rect::NOTHING;
            return None;
        }
        self.bounds = Rect::from_min_max(visible.min.floor(), visible.max.ceil());
        let size = self.bounds.size();
        self.pixels.resize(size.x as usize * size.y as usize, 0);
        Some(Canvas {
            bounds: self.bounds,
            pixels: &mut self.pixels,
        })
    }

    fn paint(&self, canvas: &mut Canvas<'_>, repair: Rect) {
        let clip = self.bounds.intersect(repair);
        if !clip.is_positive() {
            return;
        }
        let offset = clip.min - self.bounds.min;
        let stride = self.bounds.width() as usize;
        let start = offset.y as usize * stride + offset.x as usize;
        let rows = self.pixels[start..].chunks(stride);
        for (out, src) in canvas.rows(clip).zip(rows) {
            for (pixel, &color) in out.iter_mut().zip(src) {
                *pixel = blend(*pixel, color) & 0x00ff_ffff;
            }
        }
    }
}

pub(crate) fn blend(dst: u32, src: u32) -> u32 {
    let alpha = src >> 24;
    if alpha == 255 || dst == 0 {
        return src;
    }
    if src == 0 {
        return dst;
    }
    let inverse = 255 - alpha;
    let attenuate = |pair: u32| {
        let value = (pair & 0x00ff_00ff) * inverse + 0x0080_0080;
        let carry = (value >> 8) & 0x00ff_00ff;
        ((value + carry) >> 8) & 0x00ff_00ff
    };
    let rb = attenuate(dst);
    let ag = attenuate(dst >> 8);
    let background = (rb | (ag << 8)).to_be_bytes();
    let foreground = src.to_be_bytes();
    let channel = |i: usize| foreground[i].saturating_add(background[i]);
    u32::from_be_bytes(std::array::from_fn(channel))
}

struct Scene<'a> {
    desktop: Option<Desktop>,
    overlay: Option<&'a Overlay>,
}

impl Scene<'_> {
    fn measure(&self, last: Option<&Layers>, screen: Rect) -> Layers {
        let desktop = self
            .desktop
            .as_ref()
            .map_or(Rect::NOTHING, |d| *d.transform.to());
        let overlay = self
            .overlay
            .map_or(Rect::NOTHING, |layer| layer.bounds.intersect(screen));
        let mut layers = Layers {
            screen,
            desktop,
            overlay,
            changed: Damage::default(),
        };
        let Some(last) = last.filter(|last| last.desktop == desktop) else {
            layers.changed.add(screen);
            return layers;
        };
        let refreshed = self.overlay.is_some_and(|layer| layer.changed);
        if last.overlay != overlay || refreshed {
            layers.include(last.overlay);
            layers.include(overlay);
        }
        if let Some(image) = &self.desktop {
            for bounds in image.damage(screen) {
                layers.include(bounds);
            }
        }
        layers
    }

    fn compose(self, mut canvas: Canvas<'_>, repair: Damage<Rect>, scale: &mut Scaler) {
        for rect in repair.regions {
            let covered = self
                .desktop
                .as_ref()
                .is_some_and(|d| d.transform.to().contains_rect(rect));
            if !covered {
                canvas.rows(rect).for_each(|row| row.fill(0));
            }
            if let Some(desktop) = &self.desktop {
                desktop.paint(&mut canvas, rect, scale);
            }
            if let Some(layer) = self.overlay {
                layer.paint(&mut canvas, rect);
            }
        }
    }
}

pub(crate) struct Painter {
    surface: Surface<Arc<Window>, Arc<Window>>,
    scaler: Scaler,
    last: Option<Layers>,
}

impl Painter {
    pub(crate) fn new(window: Arc<Window>) -> Result<Self, SoftBufferError> {
        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window)?;
        Ok(Self {
            surface,
            scaler: Scaler::default(),
            last: None,
        })
    }

    pub(crate) fn paint(
        &mut self,
        size: [u32; 2],
        desktop: Option<Desktop>,
        overlay: Option<&Overlay>,
    ) {
        if desktop.is_none() {
            self.scaler = Scaler::default();
        }
        let scene = Scene { desktop, overlay };
        if let Err(error) = self.present(size, scene) {
            self.last = None;
            tracing::error!(%error, "Cannot present software frame");
        }
    }

    fn present(&mut self, size: [u32; 2], scene: Scene) -> Result<(), SoftBufferError> {
        let [Some(w), Some(h)] = size.map(NonZeroU32::new) else {
            self.last = None;
            return Ok(());
        };
        let extent = Vec2::new(size[0] as f32, size[1] as f32);
        let screen = Rect::from_min_size(Pos2::ZERO, extent);
        let previous = self.last.as_ref().filter(|last| last.screen == screen);
        if previous.is_none() {
            self.surface.resize(w, h)?;
        }
        let layers = scene.measure(previous, screen);
        let window = self.surface.window().clone();
        let mut buffer = self.surface.buffer_mut()?;
        let repair = layers.repair(previous, buffer.age());
        let canvas = Canvas {
            pixels: &mut buffer,
            bounds: screen,
        };
        scene.compose(canvas, repair, &mut self.scaler);
        let damage = layers.exposed(&window);
        window.pre_present_notify();
        buffer.present_with_damage(&damage)?;
        self.last = Some(layers);
        Ok(())
    }
}
