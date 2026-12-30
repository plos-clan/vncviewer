use crate::window::{Wake, WakeProxy};
use std::cell::RefCell;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, WM_CLIPBOARDUPDATE};
use winit::event_loop::EventLoopBuilder;
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::raw_window_handle::RawWindowHandle;

thread_local! {
    static SIGNAL: RefCell<Option<WakeProxy>> = const { RefCell::new(None) };
}

pub(in crate::window) struct Listener(HWND);

impl Listener {
    pub fn install(builder: &mut EventLoopBuilder<Wake>) {
        builder.with_msg_hook(|raw| {
            let message = unsafe { &*raw.cast::<MSG>() };
            if message.message == WM_CLIPBOARDUPDATE
                && let Some(proxy) = SIGNAL.with_borrow(Clone::clone)
            {
                let _ = proxy.send_event(Wake::Clipboard);
            }
            false
        });
    }

    pub fn start(raw: RawWindowHandle, proxy: &WakeProxy) -> Option<Self> {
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
