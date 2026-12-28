use emath::{Pos2, RectTransform, Vec2};
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, Touch, TouchPhase, WindowEvent};

use crate::rfb::{Pointer, PointerInput};

enum Motion {
    Move,
    Button(u8, ElementState),
    Scroll(u8),
}

pub(super) struct VncViewer {
    #[cfg(windows)]
    _grab: crate::window::KeyboardGrab,
    pub(super) transform: RectTransform,
    touch: Option<u64>,
}

impl VncViewer {
    pub fn new(transform: RectTransform) -> Self {
        Self {
            #[cfg(windows)]
            _grab: crate::window::KeyboardGrab::install(),
            transform,
            touch: None,
        }
    }

    pub fn release(&mut self, input: &mut impl PointerInput) {
        self.touch = None;
        input.release_buttons();
    }

    pub fn pointer(
        &mut self,
        position: Option<PhysicalPosition<f64>>,
        event: &WindowEvent,
        input: &mut impl PointerInput,
    ) {
        use WindowEvent::*;
        use winit::event::{MouseButton, MouseScrollDelta};
        match event {
            CursorLeft { .. } | Focused(false) => return self.release(input),
            Touch(touch) => return self.touch(touch, input),
            _ if self.touch.is_some() => return,
            _ => {}
        }
        let Some(pos) = position else { return };
        let motion = match event {
            CursorMoved { .. } => Motion::Move,
            MouseInput { state, button, .. } => {
                let mask = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 4,
                    _ => return,
                };
                Motion::Button(mask, *state)
            }
            MouseWheel { delta, .. } => {
                let y = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
                };
                if y == 0.0 {
                    return;
                }
                Motion::Scroll(if y > 0.0 { 8 } else { 16 })
            }
            _ => return,
        };
        self.update(input, pos, motion);
    }

    fn touch(&mut self, touch: &Touch, input: &mut impl PointerInput) {
        if touch.phase == TouchPhase::Started && self.touch.is_none() {
            self.touch = Some(touch.id);
        }
        if self.touch != Some(touch.id) {
            return;
        }
        let motion = match touch.phase {
            TouchPhase::Started => Motion::Button(1, ElementState::Pressed),
            TouchPhase::Moved => Motion::Move,
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.touch = None;
                Motion::Button(1, ElementState::Released)
            }
        };
        self.update(input, touch.location, motion);
    }

    fn update(
        &self,
        input: &mut impl PointerInput,
        position: PhysicalPosition<f64>,
        motion: Motion,
    ) {
        let pos = Pos2::new(position.x as f32, position.y as f32);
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
            Motion::Button(mask, ElementState::Released) => {
                if buttons & mask == 0 {
                    return;
                }
                pointer.buttons &= !mask;
            }
            Motion::Scroll(mask) => {
                let wheel = Pointer {
                    buttons: buttons | mask,
                    ..pointer
                };
                input.set_pointer(wheel);
            }
        }
        input.set_pointer(pointer);
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use emath::Rect;
    use winit::event::DeviceId;

    #[derive(Default)]
    struct Recorder(Vec<Pointer>);

    impl PointerInput for Recorder {
        fn pointer(&self) -> Option<Pointer> {
            self.0.last().copied()
        }

        fn set_pointer(&mut self, pointer: Pointer) {
            self.0.push(pointer);
        }
    }

    #[test]
    fn a_new_touch_can_take_over_after_menu_interruption() {
        let screen = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::splat(300.0));
        let remote = Rect::from_min_size(Pos2::ZERO, Vec2::splat(200.0));
        let mut viewer = VncViewer::new(RectTransform::from_to(screen, remote));
        let mut input = Recorder::default();
        let mut touch = Touch {
            device_id: DeviceId::dummy(),
            phase: TouchPhase::Started,
            location: PhysicalPosition::new(160.0, 170.0),
            force: None,
            id: 1,
        };
        viewer.touch(&touch, &mut input);
        viewer.release(&mut input);
        touch.id = 2;
        viewer.touch(&touch, &mut input);
        touch.phase = TouchPhase::Ended;
        touch.location = PhysicalPosition::new(320.0, 340.0);
        viewer.touch(&touch, &mut input);
        let expected = [(100, 100, 1), (100, 100, 0), (100, 100, 1), (199, 199, 0)];
        let events = input.0.iter().map(|p| (p.x, p.y, p.buttons));
        assert!(events.eq(expected));
    }
}
