use crate::window::{Wake, WakeProxy};
use std::sync::{Arc, OnceLock};
use winit::raw_window_handle::RawWindowHandle;
use wl_clipboard_rs::paste::Seat;
use wl_clipboard_rs::watch::{CancelHandle, ClipboardType, Watcher};

#[derive(Default)]
pub(in crate::window) struct Listener(Arc<OnceLock<Stop>>);

impl Listener {
    pub fn start(raw: RawWindowHandle, proxy: &WakeProxy) -> Option<Self> {
        if !matches!(raw, RawWindowHandle::Wayland(_)) {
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
        while let Ok(Some(_)) = watch.next_event() {
            let sent = signal.send_event(Wake::Clipboard);
            if sent.is_err() {
                return;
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
