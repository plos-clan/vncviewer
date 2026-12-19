use std::sync::Arc;
use xkeysym::Keysym;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pointer {
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) buttons: u8,
}

pub(crate) trait PointerInput {
    fn pointer(&self) -> Option<Pointer>;
    fn set_pointer(&mut self, pointer: Pointer);

    fn release_buttons(&mut self) {
        if let Some(pointer) = self.pointer().filter(|pointer| pointer.buttons != 0) {
            let released = Pointer {
                buttons: 0,
                ..pointer
            };
            self.set_pointer(released);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyStroke {
    Down(Keysym),
    Up(Keysym),
    Tap(Keysym),
    Repeat(Keysym),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InputEvent {
    Key(KeyStroke),
    Motion { point: Pointer, serial: Option<u64> },
    Buttons(Pointer),
    Clipboard(Arc<String>),
}
