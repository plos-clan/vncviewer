use std::sync::Arc;

use bytemuck::allocation::try_zeroed_vec;

use super::memory::{BUFFER_BYTES, UPDATE_HEADER_BYTES};
use super::protocol::{Page, Rectangle};
use super::{RfbResult, VncError};
use crate::frame::{Damage, Frame, ImageSize, Pixel, Raster, Rect, Regions};

type Pixels = Arc<Vec<Pixel>>;

struct Canvas {
    frame: Frame,
    missing: Regions<Rect>,
}

#[derive(Default)]
struct Storage {
    current: Option<Pixels>,
    spare: Option<(Pixels, Regions<Rect>)>,
}

impl Storage {
    fn prepare(&mut self, size: ImageSize) -> RfbResult<Canvas> {
        let mut damage = Damage::default();
        let (pixels, missing) = if let Some((mut pixels, stale)) = self.spare.take()
            && Arc::get_mut(&mut pixels).is_some()
        {
            (pixels, stale)
        } else {
            let area = size.area();
            let data = try_zeroed_vec(area).map_err(|_| VncError::FrameAllocation(area))?;
            let missing = if self.current.is_some() {
                smallvec::smallvec![size.into()]
            } else {
                damage = Damage::from(Rect::from(size));
                Regions::new()
            };
            (Arc::new(data), missing)
        };
        let frame = Frame {
            size,
            pixels,
            damage,
        };
        Ok(Canvas { frame, missing })
    }

    fn target<'a>(&self, canvas: &'a mut Canvas, covered: Option<Rect>) -> Raster<'a> {
        let size = canvas.frame.size;
        let pixels = Arc::get_mut(&mut canvas.frame.pixels).unwrap();
        let mut target = Raster { size, pixels };
        let gaps = &mut canvas.missing;
        if gaps.is_empty() {
            return target;
        }
        let source = self.current.as_deref().unwrap();
        let [stride, _] = size.dimensions();
        let mut copy = |area: Rect| {
            target.write(area, &source[area.offset(stride)..], stride);
        };
        let Some(rect) = covered else {
            gaps.drain(..).for_each(copy);
            return target;
        };
        for i in (0..gaps.len()).rev() {
            let Some(remainder) = gaps[i].subtract(rect) else {
                continue;
            };
            gaps.swap_remove(i);
            for left in remainder {
                if gaps.len() < gaps.inline_size() {
                    gaps.push(left);
                } else {
                    copy(left);
                }
            }
        }
        target
    }

    fn publish(&mut self, mut canvas: Canvas) -> Frame {
        if !canvas.missing.is_empty() {
            self.target(&mut canvas, None);
        }
        let frame = canvas.frame;
        if let Some(old) = self.current.replace(frame.pixels.clone()) {
            self.spare = Some((old, frame.damage.regions.clone()));
        }
        frame
    }
}

enum Paint {
    Bitmap,
    Solid(Pixel),
    Copy(Rect),
}

struct Change {
    rect: Rect,
    paint: Paint,
}

impl Change {
    fn apply(self, target: &mut Raster<'_>, data: &[Pixel], prior: Option<&[Pixel]>) {
        match (self.paint, prior) {
            (Paint::Bitmap, _) => {
                let [width, _] = self.rect.size.dimensions();
                target.write(self.rect, data, width);
            }
            (Paint::Solid(color), _) => target.fill(self.rect, color),
            (Paint::Copy(source), None) => target.copy(source, self.rect),
            (Paint::Copy(source), Some(previous)) => {
                let stride = target.size.dimensions()[0];
                let start = source.offset(stride);
                target.write(self.rect, &previous[start..], stride);
            }
        }
    }
}

#[derive(Default)]
struct Work {
    rectangles: usize,
    pixels: usize,
}

impl Work {
    fn admit(&mut self, count: u16) -> RfbResult<()> {
        let pending = self.rectangles + usize::from(count);
        let limit = UPDATE_HEADER_BYTES / Rectangle::HEADER_BYTES;
        if pending > limit {
            return Err(VncError::Rectangles { pending, limit });
        }
        self.rectangles = pending;
        Ok(())
    }

    fn paint(&mut self, rect: Rect, screen: ImageSize) -> RfbResult<()> {
        let pixels = self.pixels + rect.size.area();
        let limit = screen.area() + BUFFER_BYTES / size_of::<Pixel>();
        if pixels > limit {
            return Err(VncError::UpdateWork { pixels, limit });
        }
        self.pixels = pixels;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Batch {
    Direct,
    Page(Page),
    Preview,
    Overlay(Page, Rect),
}

pub(super) struct Framebuffer {
    pub(super) size: ImageSize,
    storage: Storage,
    pending: Option<Change>,
    buffer: Vec<Pixel>,
    back: Option<Canvas>,
    pub(super) batch: Batch,
    work: Work,
}

impl Framebuffer {
    pub(super) fn new(size: ImageSize) -> Self {
        Self {
            size,
            storage: Storage::default(),
            pending: None,
            buffer: Vec::new(),
            back: None,
            batch: Batch::Direct,
            work: Work::default(),
        }
    }

    pub(super) fn begin(&mut self, next: Batch, count: u16) -> RfbResult<()> {
        match (self.batch, next) {
            (Batch::Page(prev), Batch::Page(page)) if page.follows(prev) => {}
            (_, Batch::Page(page)) if page.part != 0 => {
                let Page {
                    generation, part, ..
                } = page;
                return Err(VncError::PageOrder { generation, part });
            }
            (Batch::Page(page), _) if !page.last => self.discard(),
            _ => {}
        }
        self.batch = next;
        self.work.admit(count)
    }

    fn overwrite(&mut self, rect: Rect) -> RfbResult<()> {
        self.work.paint(rect, self.size)?;
        self.pending.take_if(|previous| rect.covers(previous.rect));
        if self.pending.is_some() {
            self.compose()?;
        }
        Ok(())
    }

    pub(super) fn fill(&mut self, rect: Rect, color: Pixel) -> RfbResult<()> {
        self.overwrite(rect)?;
        self.pending = Some(Change {
            rect,
            paint: Paint::Solid(color),
        });
        Ok(())
    }

    pub(super) fn copy(&mut self, source: Rect, target: Rect) -> RfbResult<()> {
        if source == target {
            return Ok(());
        }
        self.work.paint(target, self.size)?;
        if self.pending.is_some() {
            self.compose()?;
        }
        self.pending = Some(Change {
            rect: target,
            paint: Paint::Copy(source),
        });
        Ok(())
    }

    fn compose(&mut self) -> RfbResult<()> {
        if self.back.is_some() && self.pending.is_none() {
            return Ok(());
        }
        let (back, prior) = match self.back {
            Some(ref mut back) => (back, None),
            None => {
                let frame = self.storage.prepare(self.size)?;
                let prior = self.storage.current.as_deref().map(Vec::as_slice);
                (self.back.insert(frame), prior)
            }
        };
        if let Some(change) = self.pending.take() {
            let reads = matches!(change.paint, Paint::Copy(_)) && prior.is_none();
            back.frame.damage.add(change.rect);
            let covered = (!reads).then_some(change.rect);
            let mut target = self.storage.target(back, covered);
            change.apply(&mut target, &self.buffer, prior);
        }
        Ok(())
    }

    fn allocate(&mut self, size: ImageSize) -> RfbResult<Raster<'_>> {
        let requested = size.area();
        let limit = BUFFER_BYTES / size_of::<Pixel>();
        if requested > limit {
            return Err(VncError::Staging { requested, limit });
        }
        if requested > self.buffer.len() {
            self.buffer
                .try_reserve_exact(requested - self.buffer.len())?;
            self.buffer.resize(requested, Pixel([0; 4]));
        }
        let pixels = &mut self.buffer[..requested];
        Ok(Raster { size, pixels })
    }

    pub(super) fn raster(&mut self, rect: Rect) -> RfbResult<Raster<'_>> {
        self.overwrite(rect)?;
        let size = rect.size;
        let [stride, _] = self.size.dimensions();
        if size.dimensions()[0] != stride {
            self.pending = Some(Change {
                rect,
                paint: Paint::Bitmap,
            });
            return self.allocate(size);
        }
        self.compose()?;
        let back = self.back.as_mut().unwrap();
        back.frame.damage.add(rect);
        let pixels = self.storage.target(back, Some(rect)).pixels;
        let start = rect.offset(stride);
        let pixels = &mut pixels[start..start + size.area()];
        Ok(Raster { size, pixels })
    }

    pub(super) fn overlay(&mut self, rect: Rect, id: u32) -> RfbResult<Raster<'_>> {
        let Batch::Page(page) = self.batch else {
            return Err(VncError::InvalidImageData);
        };
        if !page.revisable || page.last || id != page.generation {
            return Err(VncError::InvalidImageData);
        }
        if self.storage.current.is_none() {
            return Err(VncError::InvalidImageData);
        }
        self.work.admit(1)?;
        self.work.paint(rect, self.size)?;
        self.compose()?;
        self.batch = Batch::Overlay(page, rect);
        self.allocate(rect.size)
    }

    fn apply_overlay(&mut self, rect: Rect) -> RfbResult<Canvas> {
        let mut visible = self.storage.prepare(self.size)?;
        let update = &self.buffer[..rect.size.area()];
        let back = self.back.as_mut().unwrap();
        for canvas in [&mut visible, back] {
            let mut dest = self.storage.target(canvas, Some(rect));
            dest.write(rect, update, rect.size.dimensions()[0]);
        }
        visible.frame.damage.add(rect);
        Ok(visible)
    }

    pub(super) fn discard(&mut self) {
        self.pending = None;
        if let Some(back) = self.back.take()
            && self.storage.current.is_some()
        {
            let missing = smallvec::smallvec![self.size.into()];
            self.storage.spare = Some((back.frame.pixels, missing));
        }
        self.batch = Batch::Direct;
        self.work = Work::default();
    }

    pub(super) fn finish(&mut self) -> RfbResult<Option<Frame>> {
        if matches!(self.batch, Batch::Page(page) if !page.last) {
            return Ok(None);
        }
        let canvas = match self.batch {
            Batch::Overlay(page, rect) => {
                self.batch = Batch::Page(page);
                self.apply_overlay(rect)?
            }
            _ => {
                self.batch = Batch::Direct;
                self.work = Work::default();
                if self.pending.is_some() {
                    self.compose()?;
                }
                let Some(back) = self.back.take() else {
                    return Ok(None);
                };
                back
            }
        };
        Ok(Some(self.storage.publish(canvas)))
    }
}
