use smallvec::SmallVec;
use winit::event::KeyEvent;
use winit::keyboard::ModifiersState;
use winit::keyboard::{Key, KeyCode, KeyLocation, NamedKey, NativeKey::Xkb, PhysicalKey};
use xkeysym::Keysym;

use crate::rfb::{Input, KeyStroke};

#[derive(Default)]
pub(super) struct Keys {
    held: SmallVec<[(PhysicalKey, Keysym); 4]>,
    pub(super) physical: bool,
}

impl Keys {
    pub(super) fn pastes(&self, event: &KeyEvent) -> bool {
        if !event.state.is_pressed() || event.repeat {
            return false;
        }
        let held = |key| self.held.iter().any(|&(_, symbol)| symbol == key);
        match event.logical_key.as_ref() {
            Key::Named(NamedKey::Paste) => true,
            Key::Named(NamedKey::Insert) => {
                let shift = [Keysym::Shift_L, Keysym::Shift_R];
                shift.into_iter().any(held)
            }
            Key::Character(c) if c.eq_ignore_ascii_case("v") => {
                held(Keysym::Control_L) || held(Keysym::Control_R)
            }
            _ => false,
        }
    }

    pub(super) fn handle(&mut self, event: &KeyEvent, input: &mut Input) {
        let key = event.physical_key;
        let index = self.held.iter().position(|&(code, _)| code == key);
        if let Some(index) = index {
            let symbol = self.held[index].1;
            if !event.state.is_pressed() {
                self.release(index, input);
            } else if !self.physical && !symbol.is_modifier_key() {
                input.key(KeyStroke::Repeat(symbol));
            }
            return;
        }
        if !event.state.is_pressed() || event.repeat {
            return;
        }
        let Some(symbol) = Self::symbol(event) else {
            return;
        };
        let pressed = self.held.iter().any(|&(_, held)| held == symbol);
        self.held.push((key, symbol));
        if pressed {
            return;
        }
        let stroke = if self.physical || symbol.is_modifier_key() {
            KeyStroke::Down(symbol)
        } else {
            KeyStroke::Tap(symbol)
        };
        input.key(stroke);
    }

    fn release(&mut self, index: usize, input: &mut Input) {
        let (_, symbol) = self.held.remove(index);
        if self.held.iter().any(|&(_, held)| held == symbol) {
            return;
        }
        if self.physical || symbol.is_modifier_key() {
            input.key(KeyStroke::Up(symbol));
        } else {
            input.cancel_repeat(symbol);
        }
    }

    pub(super) fn release_all(&mut self, input: &mut Input) {
        for index in (0..self.held.len()).rev() {
            self.release(index, input);
        }
    }

    pub(super) fn reconcile(&mut self, state: ModifiersState, input: &mut Input) {
        for index in (0..self.held.len()).rev() {
            let active = match self.held[index].1 {
                Keysym::Control_L | Keysym::Control_R => state.control_key(),
                Keysym::Shift_L | Keysym::Shift_R => state.shift_key(),
                Keysym::Alt_L | Keysym::Alt_R => state.alt_key(),
                Keysym::Super_L | Keysym::Super_R => state.super_key(),
                _ => continue,
            };
            if !active {
                self.release(index, input);
            }
        }
    }

    fn symbol(event: &KeyEvent) -> Option<Keysym> {
        let key = &event.logical_key;
        if event.location == KeyLocation::Numpad
            && let Some(symbol) = Self::keypad(key)
        {
            return Some(symbol);
        }
        if let Some(text) = key.to_text() {
            let symbol = Keysym::from_char(text.chars().next()?);
            return (symbol != Keysym::NoSymbol).then_some(symbol);
        }
        if *key == NamedKey::AltGraph {
            return Some(Keysym::ISO_Level3_Shift);
        }
        if let PhysicalKey::Code(code) = event.physical_key
            && let Some(symbol) = Self::physical(code)
        {
            return Some(symbol);
        }
        match key {
            Key::Unidentified(Xkb(code)) if *code != 0 => Some(Keysym::new(*code)),
            Key::Named(named) => Self::named(*named),
            _ => None,
        }
    }

    fn keypad(key: &Key) -> Option<Keysym> {
        use Key::{Character, Named};
        use NamedKey::*;

        Some(match key.as_ref() {
            Named(ArrowLeft) => Keysym::KP_Left,
            Named(ArrowRight) => Keysym::KP_Right,
            Named(ArrowUp) => Keysym::KP_Up,
            Named(ArrowDown) => Keysym::KP_Down,
            Named(Home) => Keysym::KP_Home,
            Named(End) => Keysym::KP_End,
            Named(PageUp) => Keysym::KP_Page_Up,
            Named(PageDown) => Keysym::KP_Page_Down,
            Named(Insert) => Keysym::KP_Insert,
            Named(Delete) => Keysym::KP_Delete,
            Named(Clear) => Keysym::KP_Begin,
            Named(Enter) => Keysym::KP_Enter,
            Character("0") => Keysym::KP_0,
            Character("1") => Keysym::KP_1,
            Character("2") => Keysym::KP_2,
            Character("3") => Keysym::KP_3,
            Character("4") => Keysym::KP_4,
            Character("5") => Keysym::KP_5,
            Character("6") => Keysym::KP_6,
            Character("7") => Keysym::KP_7,
            Character("8") => Keysym::KP_8,
            Character("9") => Keysym::KP_9,
            Character("+") => Keysym::KP_Add,
            Character("-") => Keysym::KP_Subtract,
            Character("*") => Keysym::KP_Multiply,
            Character("/") => Keysym::KP_Divide,
            Character(".") => Keysym::KP_Decimal,
            Character(",") => Keysym::KP_Separator,
            Character("=") => Keysym::KP_Equal,
            _ => return None,
        })
    }

    fn physical(code: KeyCode) -> Option<Keysym> {
        use KeyCode::*;

        Some(match code {
            ShiftLeft => Keysym::Shift_L,
            ShiftRight => Keysym::Shift_R,
            ControlLeft => Keysym::Control_L,
            ControlRight => Keysym::Control_R,
            AltLeft => Keysym::Alt_L,
            AltRight => Keysym::Alt_R,
            SuperLeft => Keysym::Super_L,
            SuperRight => Keysym::Super_R,
            KeyA => Keysym::a,
            KeyB => Keysym::b,
            KeyC => Keysym::c,
            KeyD => Keysym::d,
            KeyE => Keysym::e,
            KeyF => Keysym::f,
            KeyG => Keysym::g,
            KeyH => Keysym::h,
            KeyI => Keysym::i,
            KeyJ => Keysym::j,
            KeyK => Keysym::k,
            KeyL => Keysym::l,
            KeyM => Keysym::m,
            KeyN => Keysym::n,
            KeyO => Keysym::o,
            KeyP => Keysym::p,
            KeyQ => Keysym::q,
            KeyR => Keysym::r,
            KeyS => Keysym::s,
            KeyT => Keysym::t,
            KeyU => Keysym::u,
            KeyV => Keysym::v,
            KeyW => Keysym::w,
            KeyX => Keysym::x,
            KeyY => Keysym::y,
            KeyZ => Keysym::z,
            Digit0 => Keysym::_0,
            Digit1 => Keysym::_1,
            Digit2 => Keysym::_2,
            Digit3 => Keysym::_3,
            Digit4 => Keysym::_4,
            Digit5 => Keysym::_5,
            Digit6 => Keysym::_6,
            Digit7 => Keysym::_7,
            Digit8 => Keysym::_8,
            Digit9 => Keysym::_9,
            Backquote => Keysym::grave,
            Backslash => Keysym::backslash,
            BracketLeft => Keysym::bracketleft,
            BracketRight => Keysym::bracketright,
            Comma => Keysym::comma,
            Equal => Keysym::equal,
            Minus => Keysym::minus,
            Period => Keysym::period,
            Quote => Keysym::apostrophe,
            Semicolon => Keysym::semicolon,
            Slash => Keysym::slash,
            _ => return None,
        })
    }

    fn named(key: NamedKey) -> Option<Keysym> {
        use NamedKey::*;

        Some(match key {
            ArrowLeft => Keysym::Left,
            ArrowRight => Keysym::Right,
            ArrowUp => Keysym::Up,
            ArrowDown => Keysym::Down,
            Home => Keysym::Home,
            End => Keysym::End,
            PageUp => Keysym::Page_Up,
            PageDown => Keysym::Page_Down,
            Insert => Keysym::Insert,
            Paste => Keysym::XF86_Paste,
            Delete => Keysym::Delete,
            ContextMenu => Keysym::Menu,
            Pause => Keysym::Pause,
            PrintScreen => Keysym::Print,
            CapsLock => Keysym::Caps_Lock,
            NumLock => Keysym::Num_Lock,
            ScrollLock => Keysym::Scroll_Lock,
            AudioVolumeDown => Keysym::XF86_AudioLowerVolume,
            AudioVolumeUp => Keysym::XF86_AudioRaiseVolume,
            AudioVolumeMute => Keysym::XF86_AudioMute,
            MediaPlayPause => Keysym::XF86_AudioPlay,
            MediaStop => Keysym::XF86_AudioStop,
            MediaTrackNext => Keysym::XF86_AudioNext,
            MediaTrackPrevious => Keysym::XF86_AudioPrev,
            F1 => Keysym::F1,
            F2 => Keysym::F2,
            F3 => Keysym::F3,
            F4 => Keysym::F4,
            F5 => Keysym::F5,
            F6 => Keysym::F6,
            F7 => Keysym::F7,
            F8 => Keysym::F8,
            F9 => Keysym::F9,
            F10 => Keysym::F10,
            F11 => Keysym::F11,
            F12 => Keysym::F12,
            F13 => Keysym::F13,
            F14 => Keysym::F14,
            F15 => Keysym::F15,
            F16 => Keysym::F16,
            F17 => Keysym::F17,
            F18 => Keysym::F18,
            F19 => Keysym::F19,
            F20 => Keysym::F20,
            F21 => Keysym::F21,
            F22 => Keysym::F22,
            F23 => Keysym::F23,
            F24 => Keysym::F24,
            F25 => Keysym::F25,
            F26 => Keysym::F26,
            F27 => Keysym::F27,
            F28 => Keysym::F28,
            F29 => Keysym::F29,
            F30 => Keysym::F30,
            F31 => Keysym::F31,
            F32 => Keysym::F32,
            F33 => Keysym::F33,
            F34 => Keysym::F34,
            F35 => Keysym::F35,
            _ => return None,
        })
    }
}
