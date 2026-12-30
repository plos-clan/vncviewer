use std::time::Instant;

use egui::{Id, Popup, Pos2, Ui};
use winit::event::{KeyEvent, WindowEvent};
use winit::keyboard::NamedKey;
use xkeysym::Keysym;

use crate::render::Desktop;
use crate::rfb::{Connection, KeyStroke};
use crate::window::{Layout, Window};

use super::clipboard::ClipboardSync;
use super::keys::Keys;
use super::pointer::PointerState;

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

pub(super) enum Route<'a> {
    Desktop,
    Local,
    Menu(&'a mut Option<Pos2>),
}

enum View {
    Connecting(Instant),
    Desktop(PointerState),
    Failed(String),
}

pub(super) struct VncSession {
    connection: Connection,
    pub(super) clipboard: ClipboardSync,
    keys: Keys,
    view: View,
    menu_position: Option<Pos2>,
    fullscreen: bool,
}

impl Drop for VncSession {
    fn drop(&mut self) {
        self.release();
    }
}

impl VncSession {
    pub(super) fn new(connection: Connection, window: &Window) -> Self {
        Self {
            connection,
            clipboard: ClipboardSync::new(window),
            keys: Keys::default(),
            view: View::Connecting(Instant::now()),
            menu_position: None,
            fullscreen: false,
        }
    }

    pub(super) fn present(&mut self, window: &mut Window) -> Option<Desktop> {
        let updates = self.connection.display.take().unwrap_or_else(|_| {
            self.reconnect();
            self.connection.display.take().unwrap_or_default()
        });
        if let Some(text) = updates.text {
            self.clipboard.receive(text, &mut self.connection.input);
        }
        if let Some(error) = updates.error {
            self.menu_position = None;
            self.clipboard.focus(false, &mut self.connection.input);
            self.view = View::Failed(error);
            window.repaint_ui = true;
            return None;
        }
        let frame = updates.frame?;
        let size = frame.size.dimensions().map(|n| n as u32);
        window.set_layout(Layout::Desktop(size.into()));
        let desktop = Desktop::fit(frame, window.size.into())?;
        let transform = desktop.transform.inverse();
        match &mut self.view {
            View::Desktop(viewer) => viewer.transform = transform,
            View::Connecting(start) => {
                tracing::info!(elapsed = ?start.elapsed(), "First frame ready");
                self.view = View::Desktop(PointerState::new(transform));
                let focused = window.native.has_focus();
                self.clipboard.focus(focused, &mut self.connection.input);
            }
            View::Failed(_) => return None,
        }
        Some(desktop)
    }

    pub(super) fn flush(&mut self) -> Option<Instant> {
        let deadline = self.clipboard.flush(&mut self.connection.input);
        self.connection.input.flush_samples();
        deadline
    }

    pub(super) fn set_visible(&mut self, visible: bool) {
        if !visible {
            self.release();
        }
        if self.connection.display.set_visible(visible).is_err() {
            self.reconnect();
        }
    }

    fn reconnect(&mut self) {
        self.release();
        self.connection.reopen();
        self.clipboard.reconnect();
    }

    pub(super) fn show(&mut self, ui: &mut Ui) -> Action {
        if let View::Failed(error) = &self.view {
            return Self::failure(ui, error);
        }
        self.menu(ui)
    }

    pub(super) fn local(&self) -> bool {
        self.menu_position.is_some() || matches!(self.view, View::Failed(_))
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

    pub(super) fn input(&mut self, window: &Window, event: &WindowEvent) -> Route<'_> {
        let View::Desktop(viewer) = &mut self.view else {
            return Route::Local;
        };
        let input = &mut self.connection.input;
        let local = self.menu_position.is_some();
        if let WindowEvent::Focused(focused) = event {
            self.clipboard.focus(*focused, input);
            if !focused {
                self.release();
            }
            return if local { Route::Local } else { Route::Desktop };
        }
        if local {
            return Route::Local;
        }
        match event {
            WindowEvent::ModifiersChanged(mods) => {
                self.keys.reconcile(mods.state(), input);
            }
            WindowEvent::KeyboardInput {
                event: key,
                is_synthetic,
                ..
            } => return self.key(key, *is_synthetic),
            _ => {
                let position = window.pointer.map(|(_, position)| position);
                viewer.pointer(position, event, input)
            }
        }
        Route::Desktop
    }

    fn key(&mut self, key: &KeyEvent, synthetic: bool) -> Route<'_> {
        if synthetic && key.state.is_pressed() {
            return Route::Desktop;
        }
        if key.logical_key == NamedKey::F8 {
            if !key.state.is_pressed() || key.repeat {
                return Route::Desktop;
            }
            self.release();
            return Route::Menu(&mut self.menu_position);
        }
        let input = &mut self.connection.input;
        if self.keys.pastes(key) {
            self.clipboard.paste(input);
        }
        self.keys.handle(key, input);
        Route::Desktop
    }

    fn release(&mut self) {
        let input = &mut self.connection.input;
        self.keys.release_all(input);
        if let View::Desktop(viewer) = &mut self.view {
            viewer.release(input);
        }
    }

    fn menu(&mut self, ui: &mut Ui) -> Action {
        let Some(position) = self.menu_position else {
            return Action::None;
        };
        let mut open = true;
        let id = Id::unique("vnc_f8_menu");
        let anchor = egui::PopupAnchor::Position(position);
        let popup = Popup::new(id, ui.ctx().clone(), anchor, ui.layer_id())
            .kind(egui::PopupKind::Menu)
            .layout(egui::Layout::top_down_justified(egui::Align::Min))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .open_bool(&mut open);
        let response = popup.show(|ui| self.menu_items(ui));
        if !open {
            self.menu_position = None;
        }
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
