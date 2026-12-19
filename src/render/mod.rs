mod desktop;
mod mesh;

use std::num::NonZeroU32;
use std::sync::Arc;

use egui::epaint::Primitive;
use egui::{ClippedPrimitive, Pos2, Rect, TexturesDelta, Vec2};
use fast_image_resize::Resizer;
use smallvec::SmallVec;
use softbuffer::{Context, SoftBufferError, Surface};
use winit::window::Window;

use crate::frame::{Damage, Region};
pub(crate) use desktop::Desktop;
use mesh::Atlas;

struct Canvas<'a> {
    pixels: &'a mut [u32],
    resizer: &'a mut Resizer,
    size: [u32; 2],
}

impl Canvas<'_> {
    fn rows(&mut self, rect: Rect) -> impl Iterator<Item = &mut [u32]> {
        let stride = self.size[0] as usize;
        let x = rect.left() as usize;
        let y = rect.top() as usize;
        let width = rect.width() as usize;
        self.pixels[y * stride + x..]
            .chunks_mut(stride)
            .take(rect.height() as usize)
            .map(move |row| &mut row[..width])
    }
}

impl Region for Rect {
    fn join(self, other: Self) -> (Self, f32) {
        let union = self.union(other);
        let cost = union.area() - self.area() - other.area();
        (union, cost)
    }
}

impl Damage<Rect> {
    fn include(&mut self, bounds: Rect) {
        if bounds.is_positive() {
            let pixels = Rect::from_min_max(bounds.min.floor(), bounds.max.ceil());
            self.add(pixels);
        }
    }

    fn repair(&self, last: Option<&Layers>, age: u8, screen: Rect) -> Self {
        if age == 1 && last.is_some() {
            return self.clone();
        }
        let Some(previous) = last.filter(|_| age == 2) else {
            return Self::from(screen);
        };
        let mut repair = self.clone();
        for &region in &previous.changed.regions {
            repair.add(region);
        }
        repair
    }

    fn exposed(&self, screen: Rect) -> SmallVec<[softbuffer::Rect; 8]> {
        let regions = if self.regions.is_empty() {
            std::slice::from_ref(&screen)
        } else {
            self.regions.as_slice()
        };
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

struct Layers {
    desktop: Rect,
    overlay: Rect,
    changed: Damage<Rect>,
}

pub(crate) struct Scene {
    pub shapes: Vec<ClippedPrimitive>,
    pub desktop: Option<Desktop>,
    pub density: f32,
    pub size: [u32; 2],
}

impl Scene {
    fn measure(&self, last: Option<&Layers>, screen: Rect) -> Layers {
        let desktop = self
            .desktop
            .as_ref()
            .map_or(Rect::NOTHING, |image| *image.transform.to());
        let mut overlay = Rect::NOTHING;
        for shape in &self.shapes {
            let Primitive::Mesh(mesh) = &shape.primitive else {
                continue;
            };
            let bounds = mesh.calc_bounds().intersect(shape.clip_rect);
            if bounds.is_positive() {
                overlay = overlay.union(bounds * self.density);
            }
        }
        let overlay = overlay.intersect(screen);
        let mut changed = Damage::default();
        if let Some(last) = last.filter(|last| last.desktop == desktop) {
            changed.include(last.overlay);
            changed.include(overlay);
            if let Some(image) = &self.desktop {
                image.damage(&mut changed, screen);
            }
        } else {
            changed.add(screen);
        }
        Layers {
            desktop,
            overlay,
            changed,
        }
    }

    fn compose(self, mut canvas: Canvas<'_>, repair: Damage<Rect>, atlas: &Atlas) {
        for rect in repair.regions {
            let covered = self
                .desktop
                .as_ref()
                .is_some_and(|d| d.transform.to().contains_rect(rect));
            if !covered {
                canvas.rows(rect).for_each(|row| row.fill(0));
            }
            if let Some(desktop) = &self.desktop {
                desktop.paint(&mut canvas, rect);
            }
            atlas.paint(&mut canvas, &self.shapes, rect, self.density);
        }
    }
}

pub(crate) struct Painter {
    surface: Surface<Arc<Window>, Arc<Window>>,
    atlas: Atlas,
    resizer: Resizer,
    last: Option<Layers>,
    size: [u32; 2],
}

impl Painter {
    pub(crate) fn new(
        window: Arc<Window>,
        mut fonts: TexturesDelta,
    ) -> Result<Self, SoftBufferError> {
        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window)?;
        let mut atlas = Atlas::default();
        atlas.update(&mut fonts);
        atlas.free(&mut fonts);
        Ok(Self {
            surface,
            atlas,
            resizer: Resizer::new(),
            last: None,
            size: [0; 2],
        })
    }

    pub(crate) fn paint(
        &mut self,
        scene: Scene,
        mut delta: TexturesDelta,
    ) -> Result<(), SoftBufferError> {
        if scene.desktop.is_none() {
            self.resizer.reset_internal_buffers();
        }
        self.atlas.update(&mut delta);
        let result = self.present(scene);
        if result.is_err() {
            self.last = None;
        }
        self.atlas.free(&mut delta);
        result
    }

    fn present(&mut self, scene: Scene) -> Result<(), SoftBufferError> {
        let size = scene.size;
        let [Some(w), Some(h)] = size.map(NonZeroU32::new) else {
            self.last = None;
            return Ok(());
        };
        if self.size != size {
            self.surface.resize(w, h)?;
            self.size = size;
            self.last = None;
        }
        let extent = Vec2::new(size[0] as f32, size[1] as f32);
        let screen = Rect::from_min_size(Pos2::ZERO, extent);
        let previous = self.last.as_ref();
        let layers = scene.measure(previous, screen);
        let window = self.surface.window().clone();
        let mut buffer = self.surface.buffer_mut()?;
        let repair = layers.changed.repair(previous, buffer.age(), screen);
        let canvas = Canvas {
            pixels: &mut buffer,
            resizer: &mut self.resizer,
            size,
        };
        scene.compose(canvas, repair, &self.atlas);
        let damage = layers.changed.exposed(screen);
        window.pre_present_notify();
        buffer.present_with_damage(&damage)?;
        self.last = Some(layers);
        Ok(())
    }
}
