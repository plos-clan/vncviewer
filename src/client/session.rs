use std::time::Instant;

use egui::{Context, Id, Popup, Pos2, Ui};
use winit::event::WindowEvent;
use winit::keyboard::NamedKey;
use xkeysym::Keysym;

use crate::render::Desktop;
use crate::rfb::{Connection, KeyStroke, PointerInput};
use crate::window::{Layout, Window};

use super::clipboard::ClipboardSync;
use super::keys::Keys;
use super::viewer::VncViewer;

const CTRL_ALT_DEL: &[KeyStroke] = &[
    KeyStroke::Down(Keysym::Control_L),
    KeyStroke::Down(Keysym::Alt_L),
    KeyStroke::Tap(Keysym::Delete),
    KeyStroke::Up(Keysym::Alt_L),
    KeyStroke::Up(Keysym::Control_L),
];
const SHORTCUTS: &[(&str, &[KeyStroke])] = &[
    ("Send F8", &[KeyStroke::Tap(Keysym::F8)]),
    ("Send Ctrl+Alt+Del", CTRL_ALT_DEL),
];

#[derive(Default)]
pub(super) enum Action {
    #[default]
    None,
    Disconnect,
    Fullscreen(bool),
}

enum View {
    Connecting(Instant),
    Desktop(VncViewer),
    Failed(String),
}

pub(super) struct VncSession {
    pub(super) connection: Connection,
    clipboard: ClipboardSync,
    keys: Keys,
    view: View,
    menu_position: Pos2,
    fullscreen: bool,
}

impl VncSession {
    pub(super) fn new(connection: Connection, ctx: &Context) -> Self {
        Self {
            connection,
            clipboard: ClipboardSync::new(ctx.clone()),
            keys: Keys::default(),
            view: View::Connecting(Instant::now()),
            menu_position: Pos2::ZERO,
            fullscreen: false,
        }
    }

    pub(super) fn present(&mut self, window: &mut Window) -> Option<Desktop> {
        let updates = self.connection.take();
        if let Some(text) = updates.text {
            self.clipboard.receive(text);
        }
        if let Some(error) = updates.error {
            self.view = View::Failed(error);
            return None;
        }
        if let Some(text) = self.clipboard.local_change() {
            self.connection.input.copy_text(text);
        }
        let frame = updates.frame?;
        let size = frame.size.dimensions().map(|n| n as u32);
        window.set_layout(Layout::Desktop(size.into()));
        let desktop = Desktop::fit(frame, window.size.into());
        let transform = desktop.pointer_transform(window.native.scale_factor() as f32);
        match &mut self.view {
            View::Desktop(viewer) => viewer.transform = transform,
            View::Connecting(start) => {
                tracing::info!(elapsed = ?start.elapsed(), "First framebuffer ready to present");
                self.view = View::Desktop(VncViewer::new(transform));
            }
            View::Failed(_) => return None,
        }
        Some(desktop)
    }

    pub(super) fn show(&mut self, ui: &mut Ui) -> Action {
        let panel = egui::CentralPanel::default().frame(egui::Frame::NONE);
        let content = |ui: &mut Ui| {
            match &mut self.view {
                View::Failed(error) => return Self::failure(ui, error),
                View::Desktop(viewer) => viewer.position = ui.ctx().pointer_hover_pos(),
                View::Connecting(_) => {}
            }
            self.menu(ui)
        };
        panel.show(ui, content).inner
    }

    fn failure(ui: &mut Ui, error: &str) -> Action {
        let back = ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() - 120.0).max(0.0) / 2.0);
            ui.heading("Connection failed");
            ui.add_space(8.0);
            ui.set_max_width((ui.available_width() - 32.0).min(420.0));
            let message = egui::RichText::new(error).weak();
            ui.add(egui::Label::new(message).wrap());
            ui.add_space(12.0);
            ui.button("Back").clicked()
        });
        if back.inner {
            Action::Disconnect
        } else {
            Action::None
        }
    }

    pub(super) fn input(&mut self, ctx: &Context, event: &WindowEvent) -> bool {
        if let WindowEvent::Focused(focused) = *event {
            if !focused {
                self.release();
            }
            self.clipboard.focus(focused);
            return false;
        }
        let WindowEvent::KeyboardInput {
            event: key,
            is_synthetic,
            ..
        } = event
        else {
            return false;
        };
        if *is_synthetic && key.state.is_pressed() {
            return true;
        }
        if key.logical_key == NamedKey::F8 {
            if key.state.is_pressed() && !key.repeat {
                self.open_menu(ctx);
            }
            return true;
        }
        if !matches!(self.view, View::Desktop(_)) || Popup::is_any_open(ctx) {
            return false;
        }
        self.keys.handle(key, &mut self.connection.input);
        true
    }

    pub(super) fn pointer(&mut self, ctx: &Context, event: &egui::Event) -> bool {
        let View::Desktop(viewer) = &mut self.view else {
            return false;
        };
        if Popup::is_any_open(ctx) {
            return false;
        }
        viewer.pointer(&mut self.connection.input, event)
    }

    fn release(&mut self) {
        self.keys.release_all(&mut self.connection.input);
        self.connection.input.release_buttons();
    }

    fn open_menu(&mut self, ctx: &Context) {
        self.release();
        let pointer = match &self.view {
            View::Desktop(viewer) => viewer.position,
            View::Connecting(_) => None,
            View::Failed(_) => return,
        };
        self.menu_position = pointer
            .or_else(|| ctx.pointer_latest_pos())
            .unwrap_or_else(|| ctx.content_rect().center());
        Popup::open_id(ctx, Id::unique("vnc_f8_menu"));
        ctx.request_repaint();
    }

    fn menu(&mut self, ui: &mut Ui) -> Action {
        let id = Id::unique("vnc_f8_menu");
        let anchor = egui::PopupAnchor::Position(self.menu_position);
        let popup = Popup::new(id, ui.ctx().clone(), anchor, ui.layer_id())
            .kind(egui::PopupKind::Menu)
            .layout(egui::Layout::top_down_justified(egui::Align::Min))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .open_memory(None);
        let response = popup.show(|ui| self.menu_items(ui));
        response.map_or(Action::None, |menu| menu.inner)
    }

    fn menu_items(&mut self, ui: &mut Ui) -> Action {
        ui.set_min_width(150.0);
        if ui.button("Disconnect").clicked() {
            ui.close();
            return Action::Disconnect;
        }
        if ui.checkbox(&mut self.fullscreen, "Fullscreen").changed() {
            ui.close();
            return Action::Fullscreen(self.fullscreen);
        }
        let holds = ui.checkbox(&mut self.keys.physical, "Send physical key holds");
        if holds.changed() {
            ui.close();
        }
        for &(label, sequence) in SHORTCUTS {
            if !ui.button(label).clicked() {
                continue;
            }
            for &stroke in sequence {
                self.connection.input.key(stroke);
            }
            ui.close();
        }
        Action::None
    }
}
