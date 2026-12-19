use egui::emath::RectTransform;
use egui::{Event, PointerButton, Pos2, Vec2};

use crate::rfb::{Pointer, PointerInput};

pub(super) struct VncViewer {
    #[cfg(windows)]
    _grab: crate::window::KeyboardGrab,
    pub(super) transform: RectTransform,
    pub(super) position: Option<Pos2>,
}

impl VncViewer {
    pub(super) fn new(transform: RectTransform) -> Self {
        Self {
            #[cfg(windows)]
            _grab: crate::window::KeyboardGrab::install(),
            transform,
            position: None,
        }
    }

    pub(super) fn pointer(&mut self, input: &mut impl PointerInput, event: &Event) -> bool {
        let held = input.pointer().map_or(0, |pointer| pointer.buttons);
        if let Event::MouseWheel { delta, .. } = *event {
            let Some(pos) = self.position else {
                return false;
            };
            if !self.transform.from().contains(pos) || delta.y == 0.0 {
                return false;
            }
            let button = if delta.y > 0.0 { 8 } else { 16 };
            let mut pointer = self.remote_pointer(pos, held | button);
            input.set_pointer(pointer);
            pointer.buttons = held;
            input.set_pointer(pointer);
            return false;
        }
        let (position, buttons) = match *event {
            Event::PointerMoved(position) if self.position == Some(position) => return true,
            Event::PointerMoved(position) => (position, Some(held)),
            Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } => (pos, Self::buttons(held, button, pressed)),
            Event::PointerGone => {
                self.position = None;
                input.release_buttons();
                return false;
            }
            _ => return false,
        };
        let Some(buttons) = buttons else { return false };
        self.position = Some(position);
        if held == 0 && !self.transform.from().contains(position) {
            return false;
        }
        input.set_pointer(self.remote_pointer(position, buttons));
        true
    }

    fn buttons(held: u8, button: PointerButton, pressed: bool) -> Option<u8> {
        let mask = match button {
            PointerButton::Primary => 1,
            PointerButton::Middle => 2,
            PointerButton::Secondary => 4,
            _ => return None,
        };
        if !pressed && held & mask == 0 {
            return None;
        }
        Some(if pressed { held | mask } else { held & !mask })
    }

    fn remote_pointer(&self, position: Pos2, buttons: u8) -> Pointer {
        let pixel = self.transform.transform_pos_clamped(position);
        let last = self.transform.to().max - Vec2::splat(1.0);
        let position = pixel.min(last);
        Pointer {
            x: position.x as u16,
            y: position.y as u16,
            buttons,
        }
    }
}
