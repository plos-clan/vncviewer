use winit::event_loop::OwnedDisplayHandle;
#[cfg(any(windows, target_os = "linux"))]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(any(windows, target_os = "linux"))]
use super::{NativeWindow, Wake, WakeProxy};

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
        {
            use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
            let handle = _display.display_handle().ok()?.as_raw();
            if let RawDisplayHandle::Wayland(handle) = handle {
                let ptr = handle.display.as_ptr();
                let clipboard = unsafe { smithay_clipboard::Clipboard::new(ptr) };
                return Some(Self::Wayland {
                    clipboard,
                    _display,
                });
            }
        }
        tracing::warn!(%error, "Clipboard unavailable");
        None
    }

    pub fn write(&mut self, text: &str) {
        match self {
            Self::System(system) => {
                if let Err(error) = system.set_text(text) {
                    tracing::warn!(%error, "Clipboard write failed");
                }
            }
            #[cfg(target_os = "linux")]
            Self::Wayland { clipboard, .. } => clipboard.store(text),
        }
    }

    pub fn read(&mut self) -> Option<String> {
        match self {
            Self::System(system) => system.get_text().ok(),
            #[cfg(target_os = "linux")]
            Self::Wayland { clipboard, .. } => clipboard.load().ok(),
        }
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use super::*;
    use std::sync::{Arc, OnceLock};
    use wl_clipboard_rs::paste::Seat;
    use wl_clipboard_rs::watch::{CancelHandle, ClipboardType, Watcher};

    #[derive(Default)]
    pub(crate) struct Listener(Arc<OnceLock<Stop>>);

    impl Listener {
        pub fn start(window: &NativeWindow, proxy: &WakeProxy) -> Option<Self> {
            let handle = window.window_handle().ok()?.as_raw();
            if !matches!(handle, RawWindowHandle::Wayland(_)) {
                return None;
            }
            let listener = Self::default();
            let owner = Arc::downgrade(&listener.0);
            let signal = proxy.clone();
            std::thread::spawn(move || {
                let watch = Watcher::new(ClipboardType::Regular, Seat::Unspecified);
                let Ok(watch) = watch else { return };
                let Some(stop) = owner.upgrade() else { return };
                let _ = stop.set(Stop(watch.cancel_handle()));
                drop(stop);
                Self::listen(watch, signal);
            });
            Some(listener)
        }

        fn listen(mut watch: Watcher, signal: WakeProxy) {
            loop {
                let event = watch.next_event();
                if !matches!(event, Ok(Some(_))) {
                    break;
                }
                if signal.send_event(Wake::Clipboard).is_err() {
                    break;
                }
            }
        }
    }

    struct Stop(CancelHandle);

    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use wayland::Listener;

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::cell::RefCell;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, RemoveClipboardFormatListener,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, WM_CLIPBOARDUPDATE};
    use winit::event_loop::EventLoopBuilder;
    use winit::platform::windows::EventLoopBuilderExtWindows;

    thread_local! {
        static SIGNAL: RefCell<Option<WakeProxy>> = const { RefCell::new(None) };
    }

    pub(crate) struct Listener(HWND);

    impl Listener {
        pub fn install(builder: &mut EventLoopBuilder<Wake>) {
            builder.with_msg_hook(|raw| {
                let message = unsafe { &*raw.cast::<MSG>() };
                if message.message == WM_CLIPBOARDUPDATE {
                    let proxy = SIGNAL.with_borrow(Clone::clone);
                    let _ = proxy.map(|p| p.send_event(Wake::Clipboard));
                }
                false
            });
        }

        pub fn start(window: &NativeWindow, proxy: &WakeProxy) -> Option<Self> {
            let raw = window.window_handle().ok()?.as_raw();
            let RawWindowHandle::Win32(handle) = raw else {
                return None;
            };
            let hwnd = handle.hwnd.get() as HWND;
            if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
                return None;
            }
            SIGNAL.set(Some(proxy.clone()));
            Some(Self(hwnd))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            SIGNAL.set(None);
            unsafe { RemoveClipboardFormatListener(self.0) };
        }
    }
}

#[cfg(windows)]
pub(super) use win32::Listener;
