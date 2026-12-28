use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::{Primitive, Vertex};
use egui::{ColorImage, ImageData, Mesh, Pos2, Rect, TextureId, TexturesDelta, Vec2};

use crate::render::{Canvas, Overlay, blend};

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
        layer: &mut Overlay,
        shapes: &[egui::ClippedPrimitive],
        screen: Rect,
        density: f32,
    ) {
        let mut bounds = Rect::NOTHING;
        for shape in shapes {
            if let Primitive::Mesh(mesh) = &shape.primitive {
                let clip = mesh.calc_bounds().intersect(shape.clip_rect);
                if clip.is_positive() {
                    bounds = bounds.union(clip * density);
                }
            }
        }
        let Some(mut canvas) = layer.clear(bounds.intersect(screen)) else {
            return;
        };
        for shape in shapes {
            let Primitive::Mesh(mesh) = &shape.primitive else {
                continue;
            };
            let clip = (shape.clip_rect * density).round().intersect(canvas.bounds);
            if clip.is_positive() {
                self.draw(&mut canvas, mesh, clip, density);
            }
        }
    }

    fn draw(&self, canvas: &mut Canvas<'_>, mesh: &Mesh, clip: Rect, density: f32) {
        let Some(image) = self.0.get(&mesh.texture_id) else {
            return;
        };
        let mut faces = mesh.indices.as_chunks::<3>().0;
        let target = Raster {
            image,
            clip,
            density,
        };
        while let Some((&first, tail)) = faces.split_first() {
            faces = tail;
            let vertices = first.map(|i| mesh.vertices[i as usize]);
            if let Some(&[c, b, d]) = tail.first()
                && first[2] == c
                && first[1] == b
                && target.quad(canvas, vertices, mesh.vertices[d as usize])
            {
                faces = &tail[1..];
                continue;
            }
            let triangle = Triangle::new(vertices, density);
            triangle.paint(canvas, clip, image);
        }
    }
}

struct Raster<'a> {
    image: &'a ColorImage,
    clip: Rect,
    density: f32,
}

impl Raster<'_> {
    fn quad(&self, canvas: &mut Canvas<'_>, [a, b, c]: [Vertex; 3], d: Vertex) -> bool {
        let aligned = |p: Pos2, q: Pos2, r: Pos2, s: Pos2| {
            p.x == r.x && p.y == q.y && q.x == s.x && r.y == s.y
        };
        if !aligned(a.pos, b.pos, c.pos, d.pos) || !aligned(a.uv, b.uv, c.uv, d.uv) {
            return false;
        }
        if a.color != b.color || a.color != c.color || a.color != d.color {
            return false;
        }
        let rect = Rect::from_min_max(a.pos, d.pos) * self.density;
        if !rect.is_positive() {
            return false;
        }
        let first = (rect.min - Vec2::splat(0.5)).ceil();
        let end = (rect.max - Vec2::splat(0.5)).ceil();
        let dest = Rect::from_min_max(first, end).intersect(self.clip);
        if !dest.is_positive() {
            return true;
        }
        let [r, g, b, alpha] = a.color.to_array();
        let tint = u32::from_be_bytes([alpha, r, g, b]);
        if a.uv == d.uv && a.uv == egui::epaint::WHITE_UV {
            for row in canvas.rows(dest) {
                Self::fill(row, tint);
            }
            return true;
        }
        let [w, h] = self.image.resolution();
        let size = Vec2::new(w as f32, h as f32);
        let origin = a.uv.to_vec2() * size;
        let extent = (d.uv - a.uv) * size;
        let aligned = (rect.min - rect.min.round()).length_sq() < 1e-6;
        if !aligned || (extent - rect.size()).length_sq() > 1e-6 {
            return false;
        }
        if origin.min_elem() < 0.0 || (origin - origin.round()).length_sq() > 1e-6 {
            return false;
        }
        let start = origin.round() + (dest.min - rect.min.round());
        let end = start + dest.size();
        if end.x > size.x || end.y > size.y {
            return false;
        }
        let offset = start.y as usize * w + start.x as usize;
        let rows = self.image.pixels()[offset..].chunks(w);
        for (row, texels) in canvas.rows(dest).zip(rows) {
            for (pixel, texel) in row.iter_mut().zip(texels) {
                let [r, g, b, a] = texel.to_array();
                let color = u32::from_be_bytes([a, r, g, b]);
                *pixel = blend(*pixel, Self::multiply(color, tint));
            }
        }
        true
    }

    fn fill(row: &mut [u32], color: u32) {
        if color >> 24 == 255 {
            row.fill(color);
        } else {
            row.iter_mut()
                .for_each(|pixel| *pixel = blend(*pixel, color));
        }
    }

    fn multiply(texel: u32, tint: u32) -> u32 {
        let a = texel.to_be_bytes();
        let b = tint.to_be_bytes();
        let product = |i: usize| (u16::from(a[i]) * u16::from(b[i]) + 127) / 255;
        u32::from_be_bytes(std::array::from_fn(|i| product(i) as u8))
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
        let flat = self.uv.iter().all(|v| *v == egui::epaint::WHITE_UV)
            && self.colors.iter().all(|color| *color == self.colors[0]);
        let fill = flat.then(|| Self::pack(self.colors[0].map(|v| v * 255.0)));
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
            if let Some(color) = fill {
                let span = Self::span(edges, normals, include, row.len());
                Raster::fill(&mut row[span], color);
                continue;
            }
            for pixel in row {
                draw_pixel(pixel, edges);
                edges = std::array::from_fn(|i| edges[i] + normals[i].x);
            }
        }
    }

    fn span(
        edges: [f32; 3],
        normals: [Vec2; 3],
        include: [bool; 3],
        width: usize,
    ) -> std::ops::Range<usize> {
        let mut start = 0;
        let mut end = width;
        for i in 0..3 {
            let slope = normals[i].x;
            if slope == 0.0 {
                if edges[i] < 0.0 || (edges[i] == 0.0 && !include[i]) {
                    return 0..0;
                }
                continue;
            }
            let crossing = -edges[i] / slope;
            let before = crossing.ceil() as usize;
            let after = (crossing.floor() + 1.0) as usize;
            if slope > 0.0 {
                start = start.max(if include[i] { before } else { after });
            } else {
                end = end.min(if include[i] { after } else { before });
            }
        }
        start.min(end)..end
    }

    fn shading<'a>(&self, image: &'a ColorImage) -> impl Fn(f32, f32, u32) -> u32 + 'a {
        let [a, b, c] = self.colors;
        let [u, v, origin] = self.uv;
        let du = u - origin;
        let dv = v - origin;
        let solid = (u == origin && v == origin).then(|| Self::sample(image, origin));
        move |s, t, background| {
            let sample = || Self::sample(image, origin + du * s + dv * t);
            let texel = solid.unwrap_or_else(sample);
            let color = std::array::from_fn(|i| {
                let tint = c[i] + (a[i] - c[i]) * s + (b[i] - c[i]) * t;
                texel[i] * tint
            });
            blend(background, Self::pack(color))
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

    fn pack([r, g, b, a]: [f32; 4]) -> u32 {
        u32::from_be_bytes([a, r, g, b].map(|channel| (channel + 0.5) as u8))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Color32;

    #[test]
    fn clipped_quads_match_two_triangles() {
        let colors = (0..16).map(|n| Color32::from_white_alpha(n * 17));
        let atlas = ColorImage::new([4, 4], colors.rev().collect());
        let clip = Rect::from_min_max(Pos2::new(5.0, 7.0), Pos2::new(8.0, 10.0));
        let target = Raster {
            image: &atlas,
            clip,
            density: 1.0,
        };
        let tint = Color32::from_rgba_premultiplied(80, 65, 123, 167);
        let mut mesh = Mesh::default();
        let size = Vec2::splat(4.0);
        let solid = Rect::from_min_size(Pos2::new(4.5, 5.5), size);
        let glyph = Rect::from_min_size(Pos2::new(4.0, 6.0), size);
        mesh.add_colored_rect(solid, tint);
        let uv = Rect::from_min_size(Pos2::ZERO, Vec2::splat(1.0));
        mesh.add_rect_with_uv(glyph, uv, tint);
        let mut layer = Overlay::default();
        let mut other = Overlay::default();
        let mut fast = layer.clear(clip).unwrap();
        let mut slow = other.clear(clip).unwrap();
        for group in mesh.vertices.as_chunks::<4>().0 {
            let [a, b, c, d] = *group;
            assert!(target.quad(&mut fast, [a, b, c], d));
            for vertices in [[a, b, c], [c, b, d]] {
                let triangle = Triangle::new(vertices, 1.0);
                triangle.paint(&mut slow, clip, &atlas);
            }
            assert_eq!(fast.pixels, slow.pixels);
        }
    }
}
