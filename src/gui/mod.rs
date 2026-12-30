mod fonts;
mod mesh;

use std::time::Instant;

use egui::{Context, Event, Pos2, Rect, TexturesDelta, Vec2};
use winit::event::{Ime, WindowEvent};

use crate::render::Overlay;
use crate::window::{Wake, Window};
use mesh::Atlas;

pub(crate) struct Gui {
    ctx: Context,
    pub(crate) layer: Overlay,
    state: egui_winit::State,
    atlas: Atlas,
    dirty: bool,
}

impl Gui {
    pub(crate) fn context() -> Context {
        let ctx = Context::default();
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        ctx.set_fonts(fonts::system());
        ctx
    }

    pub(crate) fn new(window: &Window, seed: Option<(Context, TexturesDelta)>) -> Self {
        let fresh = || (Self::context(), TexturesDelta::default());
        let (ctx, mut fonts) = seed.unwrap_or_else(fresh);
        let proxy = window.proxy.clone();
        ctx.set_request_repaint_callback(move |info| {
            if let Some(deadline) = Instant::now().checked_add(info.delay) {
                let _ = proxy.send_event(Wake::Repaint(deadline));
            }
        });
        let scale = window.native.scale_factor() as f32;
        let mut state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            &window.native,
            Some(scale),
            None,
            None,
        );
        state.egui_input_mut().focused = window.native.has_focus();
        let mut atlas = Atlas::default();
        atlas.update(&mut fonts);
        atlas.free(&mut fonts);
        Self {
            ctx,
            state,
            atlas,
            layer: Overlay::default(),
            dirty: true,
        }
    }

    pub(crate) fn anchor(&mut self, window: &Window) -> Pos2 {
        let scale = window.native.scale_factor();
        if let Some((device_id, position)) = window.pointer {
            let motion = WindowEvent::CursorMoved {
                device_id,
                position,
            };
            self.input(window, &motion);
            let point = position.to_logical::<f32>(scale);
            return Pos2::new(point.x, point.y);
        }
        let size = window.size.to_logical::<f32>(scale);
        Pos2::new(size.width * 0.5, size.height * 0.5)
    }

    pub(crate) fn input(&mut self, window: &Window, event: &WindowEvent) {
        let pending = &mut self.state.egui_input_mut().events;
        let motion = matches!(event, WindowEvent::CursorMoved { .. });
        if motion && matches!(pending.last(), Some(Event::PointerMoved(_))) {
            pending.pop();
        }
        if matches!(event, WindowEvent::Ime(Ime::Disabled)) {
            let clear = egui::ImeEvent::Preedit {
                text: String::new(),
                active_range_chars: None,
            };
            pending.push(Event::Ime(clear));
        }
        if self.state.on_window_event(&window.native, event).repaint {
            self.dirty = true;
            window.native.request_redraw();
        }
    }

    pub(crate) fn run<R>(
        &mut self,
        window: &Window,
        mut draw: impl FnMut(&mut egui::Ui) -> R,
    ) -> Option<R> {
        self.layer.changed = false;
        if !self.dirty && !window.repaint_ui {
            return None;
        }
        self.dirty = false;
        let input = self.state.take_egui_input(&window.native);
        let mut result = None;
        let out = self.ctx.run_ui(input, |ui| result = Some(draw(ui)));
        self.state
            .handle_platform_output(&window.native, out.platform_output);
        let density = out.pixels_per_point;
        let shapes = self.ctx.tessellate(out.shapes, density);
        let mut textures = out.textures_delta;
        let size = window.size.cast::<f32>();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(size.width, size.height));
        self.atlas.update(&mut textures);
        self.atlas.paint(&mut self.layer, &shapes, screen, density);
        self.atlas.free(&mut textures);
        result
    }
}
