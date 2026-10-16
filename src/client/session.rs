use arboard::Clipboard;
use egui::{ColorImage, Ui};
use miniquad::{KeyCode, window};
use vnc::{ClientKeyEvent, ClientMouseEvent, Screen as VncScreen, VncEvent, X11Event};

#[cfg(windows)]
use crate::platform::windows;

use super::connection::Connection;
use super::viewer::VncViewer;

const VIEWER_WINDOW_SIZE: (u32, u32) = (1200, 1024);

#[derive(Default)]
struct Fullscreen {
    on: bool,
    #[cfg(windows)]
    windowed: Option<windows::WindowState>,
}

impl Fullscreen {
    fn set(&mut self) {
        #[cfg(windows)]
        {
            let fullscreen = windows::WindowState::fullscreen;
            self.windowed = self.on.then(fullscreen).flatten();
        }

        #[cfg(not(windows))]
        window::set_fullscreen(self.on);
    }
}

pub(crate) struct VncSession {
    connection: Connection,
    desktop_texture: Option<egui::TextureHandle>,
    error: Option<String>,
    latest_mouse_event: ClientMouseEvent,
    pub(crate) f8_menu_pos: egui::Pos2,
    resized_window: bool,
    fullscreen: Fullscreen,
    #[cfg(windows)]
    _keyboard_grab: windows::KeyboardGrab,
}

impl VncSession {
    pub(crate) fn new(connection: Connection) -> Self {
        Self {
            connection,
            desktop_texture: None,
            error: None,
            latest_mouse_event: Default::default(),
            f8_menu_pos: egui::pos2(0.0, 0.0),
            resized_window: false,
            fullscreen: Fullscreen::default(),
            #[cfg(windows)]
            _keyboard_grab: windows::KeyboardGrab::install(),
        }
    }

    pub(crate) fn ui(&mut self, ui: &mut Ui) -> bool {
        let mut disconnect = false;

        if let Some(error) = &self.error {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() - 120.0).max(0.0) / 2.0);
                ui.heading("Connection failed");
                ui.add_space(8.0);
                ui.set_max_width((ui.available_width() - 32.0).min(420.0));
                ui.add(egui::Label::new(egui::RichText::new(error).weak()).wrap());
                ui.add_space(12.0);

                disconnect = ui.button("Back").clicked();
            });

            return disconnect;
        }

        if let Some(texture) = &self.desktop_texture {
            let vnc_widget = VncViewer {
                texture,
                input_tx: &self.connection.input,
                latest_mouse_event: &mut self.latest_mouse_event,
            };
            ui.add(vnc_widget);
        }

        disconnect || self.context_menu(ui)
    }

    fn context_menu(&mut self, ui: &mut Ui) -> bool {
        let mut disconnect = false;

        egui::Popup::new(
            egui::Id::unique("vnc_f8_menu"),
            ui.ctx().clone(),
            egui::PopupAnchor::Position(self.f8_menu_pos),
            ui.layer_id(),
        )
        .kind(egui::PopupKind::Menu)
        .layout(egui::Layout::top_down_justified(egui::Align::Min))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .open_memory(None)
        .show(|ui| {
            ui.set_min_width(150.0);

            if ui.button("Disconnect").clicked() {
                disconnect = true;
                ui.close();
            }

            if ui.checkbox(&mut self.fullscreen.on, "Fullscreen").changed() {
                self.fullscreen.set();
                ui.close();
            }

            if ui.button("Send F8").clicked() {
                for down in [true, false] {
                    let event = ClientKeyEvent {
                        keycode: KeyCode::F8 as u32,
                        down,
                    };
                    self.send_input(X11Event::KeyEvent(event));
                }
                ui.close();
            }

            if ui.button("Send Ctrl+Alt+Del").clicked() {
                for (keycode, down) in [
                    (KeyCode::LeftControl as u32, true),
                    (KeyCode::LeftAlt as u32, true),
                    (KeyCode::Delete as u32, true),
                    (KeyCode::Delete as u32, false),
                    (KeyCode::LeftAlt as u32, false),
                    (KeyCode::LeftControl as u32, false),
                ] {
                    let event = ClientKeyEvent { keycode, down };
                    self.send_input(X11Event::KeyEvent(event));
                }
                ui.close();
            }
        });

        disconnect
    }

    pub(crate) fn handle_events(&mut self, ctx: &egui::Context, clipboard: &mut Option<Clipboard>) {
        while let Ok(event) = self.connection.events.try_recv() {
            match event {
                VncEvent::SetResolution(screen) => {
                    let VncScreen { width, height } = screen;
                    let size = [width as usize, height as usize];
                    let image = ColorImage::filled(size, egui::Color32::BLACK);
                    self.desktop_texture =
                        Some(ctx.load_texture("vnc_desktop", image, egui::TextureOptions::LINEAR));
                }
                VncEvent::RawImage(rect, data) => {
                    let Some(texture) = &mut self.desktop_texture else {
                        continue;
                    };
                    let size = [rect.width as usize, rect.height as usize];
                    let image = Self::desktop_image(size, &data);
                    let position = [rect.x as usize, rect.y as usize];
                    texture.set_partial(position, image, egui::TextureOptions::LINEAR);
                    self.resize_window_once();
                }
                VncEvent::Text(text) => {
                    let result = clipboard.as_mut().map(|c| c.set_text(text));
                    match result {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            tracing::error!("Clipboard write failed: {e}")
                        }
                        None => {
                            tracing::error!("Local clipboard is unavailable")
                        }
                    }
                }
                VncEvent::Error(error) => {
                    self.error = Some(error);
                }
                _ => {}
            }
        }
    }

    fn desktop_image(size: [usize; 2], data: &[u8]) -> ColorImage {
        assert_eq!(data.len(), size[0] * size[1] * 4);
        let pixels = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, _]| egui::Color32::from_rgb(r, g, b))
            .collect();
        ColorImage::new(size, pixels)
    }

    fn resize_window_once(&mut self) {
        if self.resized_window {
            return;
        }

        #[cfg(windows)]
        windows::set_window_resizable(true);

        window::set_window_size(VIEWER_WINDOW_SIZE.0, VIEWER_WINDOW_SIZE.1);
        self.resized_window = true;
    }

    pub(crate) fn send_input(&self, event: X11Event) {
        if let Err(e) = self.connection.input.try_send(event) {
            tracing::error!("Failed to send VNC input: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tight_gradient_events_keep_their_colors_when_rendered() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;

        let fixture = include_bytes!("../../tests/fixtures/tight-gradient-rgb888.bin");
        let (stream, mut server) = tokio::io::duplex(1024);
        server.write_all(fixture).await.unwrap();
        let connector = vnc::VncConnector::new(stream)
            .allow_shared(true)
            .set_pixel_format(vnc::PixelFormat::rgba())
            .build()
            .unwrap();
        let client = connector.try_start().await.unwrap().finish().unwrap();
        let receive = async {
            loop {
                let event = client.recv_event().await.unwrap();
                if let VncEvent::RawImage(rect, data) = event {
                    let size = [rect.width as usize, rect.height as usize];
                    break VncSession::desktop_image(size, &data);
                }
            }
        };
        let image = tokio::time::timeout(Duration::from_secs(3), receive)
            .await
            .unwrap();
        let expected = [
            [10, 20, 30, 255],
            [20, 30, 40, 255],
            [30, 40, 50, 255],
            [50, 60, 70, 255],
        ];
        let colors: Vec<_> = image.pixels.iter().map(|p| p.to_array()).collect();
        assert_eq!(colors, expected);
        client.close().await.unwrap();
    }

    #[test]
    fn desktop_pixels_are_opaque_for_every_unused_byte_value() {
        let bytes: Vec<_> = (0..=255).flat_map(|unused| [40, 80, 120, unused]).collect();
        let image = VncSession::desktop_image([16, 16], &bytes);
        let expected = vec![egui::Color32::from_rgb(40, 80, 120); 256];
        assert_eq!(image.pixels, expected);
    }

    #[test]
    fn zero_padding_preserves_gradient_colors_and_black_pixels() {
        let data = [220, 180, 40, 0, 0, 0, 0, 0, 220, 180, 40, 255, 0, 0, 0, 255];
        let image = VncSession::desktop_image([2, 2], &data);
        let expected = [
            [220, 180, 40, 255],
            [0, 0, 0, 255],
            [220, 180, 40, 255],
            [0, 0, 0, 255],
        ];
        let actual: Vec<_> = image.pixels.iter().map(|pixel| pixel.to_array()).collect();
        assert_eq!(actual, expected);
    }
}
