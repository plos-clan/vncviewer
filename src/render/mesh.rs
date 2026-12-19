use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::{Primitive, Vertex};
use egui::{ColorImage, ImageData, Mesh, Pos2, Rect, TextureId, TexturesDelta, Vec2};

use super::Canvas;

#[derive(Default)]
pub(super) struct Atlas(HashMap<TextureId, Arc<ColorImage>>);

impl Atlas {
    pub fn free(&mut self, changes: &mut TexturesDelta) {
        for id in changes.free.drain() {
            self.0.remove(&id);
        }
    }

    pub fn update(&mut self, changes: &mut TexturesDelta) {
        for (id, group) in changes.set.drain() {
            for update in group {
                self.apply(id, update);
            }
        }
    }

    fn apply(&mut self, id: TextureId, update: egui::epaint::ImageDelta) {
        let ImageData::Color(image) = update.image;
        let Some([x, y]) = update.pos else {
            self.0.insert(id, image);
            return;
        };
        let atlas = self.0.get_mut(&id).expect("allocated texture");
        let stride = atlas.resolution()[0];
        let start = y * stride + x;
        let output = &mut Arc::make_mut(atlas).pixels_mut()[start..];
        let width = image.resolution()[0];
        for (row, data) in output.chunks_mut(stride).zip(image.pixels().chunks(width)) {
            row[..width].copy_from_slice(data);
        }
    }

    pub fn paint(
        &self,
        canvas: &mut Canvas<'_>,
        shapes: &[egui::ClippedPrimitive],
        damage: Rect,
        density: f32,
    ) {
        for shape in shapes {
            let Primitive::Mesh(mesh) = &shape.primitive else {
                continue;
            };
            let clip = (shape.clip_rect * density).intersect(damage);
            if clip.is_positive() {
                self.draw(canvas, mesh, clip, density);
            }
        }
    }

    fn draw(&self, canvas: &mut Canvas<'_>, mesh: &Mesh, clip: Rect, density: f32) {
        let Some(image) = self.0.get(&mesh.texture_id) else {
            return;
        };
        for face in mesh.indices.as_chunks::<3>().0 {
            let vertices = face.map(|i| mesh.vertices[i as usize]);
            let triangle = Triangle::new(vertices, density);
            triangle.paint(canvas, clip, image);
        }
    }
}

struct Triangle {
    points: [Pos2; 3],
    uv: [Pos2; 3],
    colors: [[f32; 4]; 3],
}

impl Triangle {
    fn new(mut vertices: [Vertex; 3], density: f32) -> Self {
        let [a, b, c] = vertices.map(|v| v.pos);
        if (b - a).rot90().dot(c - a) > 0.0 {
            vertices.swap(1, 2);
        }
        Self {
            points: vertices.map(|v| (v.pos.to_vec2() * density).to_pos2()),
            uv: vertices.map(|v| v.uv),
            colors: vertices.map(|v| v.color.to_array().map(|c| f32::from(c) / 255.0)),
        }
    }

    fn paint(&self, canvas: &mut Canvas<'_>, clip: Rect, image: &ColorImage) {
        let [a, b, c] = self.points;
        let bounds = Rect::from_points(&self.points).intersect(clip);
        if !bounds.is_positive() {
            return;
        }
        let edges = [c - b, a - c, b - a];
        let normals = edges.map(|v| Vec2::new(-v.y, v.x));
        let area = normals[0].dot(a - b);
        if area <= f32::EPSILON {
            return;
        }
        let include = edges.map(|v| v.y < 0.0 || (v.y == 0.0 && v.x > 0.0));
        let shade = self.shading(image);
        let inverse = area.recip();
        let draw_pixel = |pixel: &mut u32, weights: [f32; 3]| {
            let inside = |i: usize| weights[i] > 0.0 || (weights[i] == 0.0 && include[i]);
            if (0..3).all(inside) {
                *pixel = shade(weights[0] * inverse, weights[1] * inverse, *pixel);
            }
        };
        let rect = Rect::from_min_max(bounds.min.floor(), bounds.max.ceil());
        for (y, row) in canvas.rows(rect).enumerate() {
            let point = rect.min + Vec2::new(0.5, y as f32 + 0.5);
            let offsets = [b, c, a].map(|origin| point - origin);
            let mut edges = std::array::from_fn(|i| normals[i].dot(offsets[i]));
            for pixel in row {
                draw_pixel(pixel, edges);
                edges = std::array::from_fn(|i| edges[i] + normals[i].x);
            }
        }
    }

    fn shading<'a>(&self, image: &'a ColorImage) -> impl Fn(f32, f32, u32) -> u32 + 'a {
        let [a, b, c] = self.colors;
        let [u, v, origin] = self.uv;
        let du = u - origin;
        let dv = v - origin;
        let solid = (u == origin && v == origin).then(|| Self::sample(image, origin));
        let flat = solid.filter(|_| a == c && b == c);
        let fill = flat.map(|color| std::array::from_fn(|i| color[i] * c[i]));
        move |s, t, background| {
            if let Some(color) = fill {
                return Self::blend(background, color);
            }
            let texel = solid.unwrap_or_else(|| Self::sample(image, origin + du * s + dv * t));
            let color = std::array::from_fn(|i| {
                let tint = c[i] + (a[i] - c[i]) * s + (b[i] - c[i]) * t;
                texel[i] * tint
            });
            Self::blend(background, color)
        }
    }

    fn sample(image: &ColorImage, uv: Pos2) -> [f32; 4] {
        let [width, height] = image.resolution();
        let axis = |uv: f32, dim: usize| {
            let p = (uv * dim as f32 - 0.5).clamp(0.0, (dim - 1) as f32);
            let i = p as usize;
            (i, (i + 1).min(dim - 1), p - i as f32)
        };
        let (x, next_x, tx) = axis(uv.x, width);
        let (y, next_y, ty) = axis(uv.y, height);
        let row = |y: usize| {
            let line = &image.pixels()[y * width..];
            let a = line[x].to_array().map(f32::from);
            let b = line[next_x].to_array().map(f32::from);
            std::array::from_fn::<_, 4, _>(|i| a[i] + (b[i] - a[i]) * tx)
        };
        let a = row(y);
        let b = row(next_y);
        std::array::from_fn(|i| a[i] + (b[i] - a[i]) * ty)
    }

    fn blend(background: u32, [r, g, b, a]: [f32; 4]) -> u32 {
        let [_, dr, dg, db] = background.to_be_bytes();
        let opacity = 1.0 - a / 255.0;
        let mix = |src, dst| (src + f32::from(dst) * opacity + 0.5) as u8;
        u32::from_be_bytes([0, mix(r, dr), mix(g, dg), mix(b, db)])
    }
}
