#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod win32;

use winit::event_loop::OwnedDisplayHandle;

#[cfg(target_os = "linux")]
pub(super) use wayland::Listener;
#[cfg(windows)]
pub(super) use win32::Listener;

pub(crate) enum Clipboard {
    System(arboard::Clipboard),
    #[cfg(target_os = "linux")]
    Wayland {
        clipboard: smithay_clipboard::Clipboard,
        _display: OwnedDisplayHandle,
    },
}

impl Clipboard {
    pub(crate) fn open(_display: OwnedDisplayHandle) -> Option<Self> {
        let error = match arboard::Clipboard::new() {
            Ok(system) => return Some(Self::System(system)),
            Err(error) => error,
        };
        #[cfg(target_os = "linux")]
        if let Some(clipboard) = Self::wayland(_display) {
            return Some(clipboard);
        }
        tracing::warn!(%error, "Clipboard unavailable");
        None
    }

    #[cfg(target_os = "linux")]
    fn wayland(_display: OwnedDisplayHandle) -> Option<Self> {
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
        let handle = _display.display_handle().ok()?.as_raw();
        let RawDisplayHandle::Wayland(handle) = handle else {
            return None;
        };
        let ptr = handle.display.as_ptr();
        let clipboard = unsafe { smithay_clipboard::Clipboard::new(ptr) };
        Some(Self::Wayland {
            clipboard,
            _display,
        })
    }

    pub(crate) fn write(&mut self, text: &str) {
        let result = match self {
            Self::System(system) => system.set_text(text),
            #[cfg(target_os = "linux")]
            Self::Wayland { clipboard, .. } => return clipboard.store(text),
        };
        if let Err(error) = result {
            tracing::warn!(%error, "Clipboard write failed");
        }
    }

    pub(crate) fn read(&mut self) -> Option<String> {
        match self {
            Self::System(system) => system.get_text().ok(),
            #[cfg(target_os = "linux")]
            Self::Wayland { clipboard, .. } => clipboard.load().ok(),
        }
    }
}
