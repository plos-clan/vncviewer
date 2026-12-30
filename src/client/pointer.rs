use emath::{Pos2, RectTransform, Vec2};
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, Touch};
use winit::event::{TouchPhase, WindowEvent};

use crate::rfb::{Pointer, PointerInput};

enum Motion {
    Move,
    Button(u8, ElementState),
    Scroll(u8),
}

impl Motion {
    fn mouse(event: &WindowEvent) -> Option<Self> {
        use WindowEvent::*;
        if let MouseInput { button, state, .. } = event {
            let mask = match button {
                MouseButton::Left => 1,
                MouseButton::Middle => 2,
                MouseButton::Right => 4,
                _ => return None,
            };
            return Some(Self::Button(mask, *state));
        }
        let delta = match event {
            CursorMoved { .. } => return Some(Self::Move),
            MouseWheel { delta, .. } => delta,
            _ => return None,
        };
        let y = match delta {
            MouseScrollDelta::LineDelta(_, y) => *y,
            MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
        };
        (y != 0.0).then_some(Self::Scroll(if y > 0.0 { 8 } else { 16 }))
    }
}

pub(super) struct PointerState {
    #[cfg(windows)]
    _grab: crate::window::KeyboardGrab,
    pub(super) transform: RectTransform,
    touch: Option<u64>,
}

impl PointerState {
    pub(super) fn new(transform: RectTransform) -> Self {
        Self {
            #[cfg(windows)]
            _grab: crate::window::KeyboardGrab::install(),
            transform,
            touch: None,
        }
    }

    pub(super) fn release(&mut self, input: &mut impl PointerInput) {
        self.touch = None;
        input.release_buttons();
    }

    pub(super) fn pointer(
        &mut self,
        position: Option<PhysicalPosition<f64>>,
        event: &WindowEvent,
        input: &mut impl PointerInput,
    ) {
        let (pos, motion) = match event {
            WindowEvent::CursorLeft { .. } => return self.release(input),
            WindowEvent::Touch(touch) => (Some(touch.location), self.touch(touch)),
            _ if self.touch.is_some() => return,
            _ => (position, Motion::mouse(event)),
        };
        let (Some(pos), Some(motion)) = (pos, motion) else {
            return;
        };
        let pos = Pos2::new(pos.x as f32, pos.y as f32);
        let buttons = input.pointer().map_or(0, |p| p.buttons);
        if buttons == 0 && !self.transform.from().contains(pos) {
            return;
        }
        let last = self.transform.to().max - Vec2::splat(1.0);
        let pixel = self.transform.transform_pos_clamped(pos).min(last);
        let mut pointer = Pointer {
            x: pixel.x as u16,
            y: pixel.y as u16,
            buttons,
        };
        match motion {
            Motion::Move => {}
            Motion::Button(mask, ElementState::Pressed) => pointer.buttons |= mask,
            Motion::Button(mask, ElementState::Released) if buttons & mask == 0 => return,
            Motion::Button(mask, ElementState::Released) => pointer.buttons &= !mask,
            Motion::Scroll(mask) => {
                pointer.buttons |= mask;
                input.set_pointer(pointer);
                pointer.buttons = buttons;
            }
        }
        input.set_pointer(pointer);
    }

    fn touch(&mut self, touch: &Touch) -> Option<Motion> {
        if touch.phase == TouchPhase::Started && self.touch.is_none() {
            self.touch = Some(touch.id);
        }
        if self.touch != Some(touch.id) {
            return None;
        }
        Some(match touch.phase {
            TouchPhase::Started => Motion::Button(1, ElementState::Pressed),
            TouchPhase::Moved => Motion::Move,
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.touch = None;
                Motion::Button(1, ElementState::Released)
            }
        })
    }
}
