use std::sync::Arc;
use std::time::Instant;

use egui::FontData;
use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use system_fonts::{FontStyle, FoundFontSource, find_for_system_locale};
use winit::event::WindowEvent;

use crate::render::{Desktop, Painter, Scene};
use crate::window::{Wake, Window};

pub(crate) struct Gui {
    pub(crate) ctx: egui::Context,
    state: egui_winit::State,
    painter: Painter,
    started: Instant,
}

impl Gui {
    pub(crate) fn context() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        use FoundFontSource::{Bytes, Path};

        let (_, _, fonts) = find_for_system_locale(FontStyle::Sans);
        for font in fonts {
            let data = match font.source {
                Path(path) => std::fs::read(path).ok().map(FontData::from_owned),
                Bytes(bytes) => Some(FontData::from_blob(Arc::new(bytes), 0)),
            };
            let Some(data) = data else { continue };
            let family = InsertFontFamily {
                family: egui::FontFamily::Proportional,
                priority: FontPriority::Lowest,
            };
            let insert = FontInsert {
                name: font.key,
                data,
                families: vec![family],
            };
            ctx.add_font(insert);
        }
        ctx
    }

    pub(crate) fn new(window: &Window, ctx: egui::Context, fonts: egui::TexturesDelta) -> Self {
        let proxy = window.proxy.clone();
        ctx.set_request_repaint_callback(move |info| {
            if let Some(deadline) = Instant::now().checked_add(info.delay) {
                let _ = proxy.send_event(Wake::Repaint(deadline));
            }
        });
        let scale = window.native.scale_factor() as f32;
        let state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            &window.native,
            Some(scale),
            None,
            None,
        );
        let painter = Painter::new(window.native.clone(), fonts).expect("create software surface");
        Self {
            ctx,
            state,
            painter,
            started: Instant::now(),
        }
    }

    pub(crate) fn input(
        &mut self,
        window: &Window,
        event: &WindowEvent,
        mut pointer: impl FnMut(&egui::Context, &egui::Event) -> bool,
    ) {
        use egui::Event::{MouseWheel, PointerButton, PointerGone, PointerMoved};

        let motion = matches!(event, WindowEvent::CursorMoved { .. });
        let entering = motion && !self.state.is_pointer_in_window();
        let pending = &mut self.state.egui_input_mut().events;
        if motion && matches!(pending.last(), Some(PointerMoved(_))) {
            pending.pop();
        }
        let start = pending.len();
        let response = self.state.on_window_event(&window.native, event);
        for event in &self.state.egui_input().events[start..] {
            match event {
                PointerMoved(_) if !entering => {}
                PointerButton { .. } | PointerGone | MouseWheel { .. } => {}
                _ => continue,
            }
            if pointer(&self.ctx, event) && motion {
                return;
            }
        }
        if response.repaint {
            window.native.request_redraw();
        }
    }

    pub(crate) fn run_ui<R: Default>(
        &mut self,
        window: &Window,
        desktop: Option<Desktop>,
        mut draw: impl FnMut(&mut egui::Ui) -> R,
    ) -> R {
        let mut scene = Scene {
            desktop,
            density: window.native.scale_factor() as f32,
            size: window.size.into(),
            shapes: Vec::new(),
        };
        let mut result = R::default();
        let mut textures = egui::TexturesDelta::default();
        let size = egui::Vec2::from(scene.size.map(|n| n as f32));
        let points = size / scene.density;
        if scene.desktop.is_none() || self.needs_ui(points, scene.density) {
            let input = self.input_for_frame(points, scene.density);
            let output = self.ctx.run_ui(input, |ui| result = draw(ui));
            let platform = output.platform_output;
            self.state.handle_platform_output(&window.native, platform);
            scene.density = output.pixels_per_point;
            scene.shapes = self.ctx.tessellate(output.shapes, scene.density);
            textures = output.textures_delta;
        }
        if let Err(error) = self.painter.paint(scene, textures) {
            tracing::error!(%error, "Cannot present software frame");
        }
        result
    }

    fn needs_ui(&self, points: egui::Vec2, density: f32) -> bool {
        if !self.state.egui_input().events.is_empty() || self.ctx.has_requested_repaint() {
            return true;
        }
        if self.ctx.pixels_per_point() != density || self.ctx.content_rect().size() != points {
            return true;
        }
        egui::Popup::is_any_open(&self.ctx)
    }

    fn input_for_frame(&mut self, points: egui::Vec2, scale: f32) -> egui::RawInput {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, points);
        let input = self.state.egui_input_mut();
        input.screen_rect = Some(rect);
        input.time = Some(self.started.elapsed().as_secs_f64());
        let viewport = input.viewports.entry(input.viewport_id).or_default();
        viewport.native_pixels_per_point = Some(scale);
        viewport.inner_rect = Some(rect);
        input.take()
    }
}
