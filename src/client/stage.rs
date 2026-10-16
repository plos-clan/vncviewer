use arboard::Clipboard;
use miniquad::{EventHandler, KeyCode, KeyMods, MouseButton, window};
use tokio::runtime::Handle;
use vnc::{ClientKeyEvent, X11Event};

use crate::egui::EguiMq;
#[cfg(windows)]
use crate::platform::windows;

use super::connect::ConnectForm;
use super::connection::Connection;
use super::session::VncSession;

pub(crate) struct Stage {
    egui_mq: EguiMq,
    rt_handle: Handle,
    connect_form: ConnectForm,
    vnc: Option<VncSession>,
    clipboard: Option<Clipboard>,
}

impl Stage {
    pub(crate) fn new(egui_mq: EguiMq, rt_handle: Handle) -> Self {
        Self {
            egui_mq,
            rt_handle,
            connect_form: ConnectForm::default(),
            vnc: None,
            clipboard: Clipboard::new().ok(),
        }
    }

    fn send_key(&self, keycode: KeyCode, down: bool) {
        let miniquad_key_to_x11_keysym = |key| {
            let key_val = key as u32;
            if (KeyCode::A as u32..=KeyCode::Z as u32).contains(&key_val) {
                key_val + 0x020
            } else {
                key_val
            }
        };

        if let Some(vnc) = &self.vnc {
            let keycode = miniquad_key_to_x11_keysym(keycode);
            let event = ClientKeyEvent { keycode, down };
            vnc.send_input(X11Event::KeyEvent(event));
        }
    }

    fn send_local_clipboard(&mut self) {
        let Some(vnc) = &self.vnc else {
            return;
        };

        match self.clipboard.as_mut().map(Clipboard::get_text) {
            Some(Ok(text)) => vnc.send_input(X11Event::CopyText(text)),
            Some(Err(e)) => {
                tracing::error!("Failed to read local clipboard: {}", e)
            }
            None => tracing::error!("Local clipboard is unavailable"),
        }
    }
}

impl EventHandler for Stage {
    fn update(&mut self) {}

    fn draw(&mut self) {
        if let Some(vnc) = &mut self.vnc {
            vnc.handle_events(&self.egui_mq.ctx, &mut self.clipboard);
        }
        let mut request = None;
        let mut disconnect = false;

        self.egui_mq.run_ui(|ui| {
            if let Some(vnc) = &mut self.vnc {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
                    .show(ui, |ui| disconnect = vnc.ui(ui));
            } else {
                request = egui::Frame::central_panel(ui.style())
                    .show(ui, |ui| self.connect_form.ui(ui))
                    .inner;
            }
        });

        if disconnect {
            self.vnc = None;
            #[cfg(windows)]
            windows::set_window_resizable(false);
        }

        if self.vnc.is_none() {
            let ctx = &self.egui_mq.ctx;
            let size = ctx.globally_used_rect().size() * ctx.pixels_per_point();
            let (width, height) = (size.x.round() as u32, size.y.round() as u32);
            let screen = window::screen_size();
            if (screen.0 as u32, screen.1 as u32) != (width, height) {
                window::set_window_size(width, height);
            }
        }

        if let Some(request) = request {
            let connection = Connection::spawn(request, &self.rt_handle);
            self.vnc = Some(VncSession::new(connection));
        }
    }

    fn window_restored_event(&mut self) {
        self.send_local_clipboard();
    }

    fn mouse_motion_event(&mut self, x: f32, y: f32) {
        self.egui_mq.mouse_motion_event(x, y);
    }

    fn mouse_wheel_event(&mut self, dx: f32, dy: f32) {
        self.egui_mq.mouse_wheel_event(dx, dy);
    }

    fn mouse_button_down_event(&mut self, mb: MouseButton, x: f32, y: f32) {
        self.egui_mq.mouse_button_event(mb, x, y, true);
    }

    fn mouse_button_up_event(&mut self, mb: MouseButton, x: f32, y: f32) {
        self.egui_mq.mouse_button_event(mb, x, y, false);
    }

    fn char_event(&mut self, character: char, _keymods: KeyMods, _repeat: bool) {
        self.egui_mq.char_event(character);
    }

    fn key_down_event(&mut self, keycode: KeyCode, keymods: KeyMods, _repeat: bool) {
        self.egui_mq.key_event(keycode, keymods, true);
        if keycode == KeyCode::F8 {
            let ctx = &self.egui_mq.ctx;
            let popup_id = egui::Id::unique("vnc_f8_menu");
            let pos = ctx
                .pointer_latest_pos()
                .or_else(|| ctx.pointer_hover_pos())
                .unwrap_or_else(|| ctx.content_rect().center());

            if let Some(vnc) = &mut self.vnc {
                vnc.f8_menu_pos = pos;
                egui::Popup::open_id(ctx, popup_id);
                return;
            }
        }

        self.send_key(keycode, true);
    }

    fn key_up_event(&mut self, keycode: KeyCode, keymods: KeyMods) {
        self.egui_mq.key_event(keycode, keymods, false);
        if keycode == KeyCode::F8 && self.vnc.is_some() {
            return;
        }

        self.send_key(keycode, false);
    }
}
