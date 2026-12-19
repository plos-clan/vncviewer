use std::cell::Cell;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_ESCAPE, VK_F10, VK_LMENU, VK_LWIN, VK_RMENU, VK_RWIN, VK_SNAPSHOT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub(crate) struct KeyboardGrab(HHOOK);

thread_local! {
    static SHORTCUTS: Cell<u8> = const { Cell::new(0) };
}

impl KeyboardGrab {
    pub(crate) fn install() -> Self {
        let hook = unsafe {
            let module = GetModuleHandleW(null_mut());
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(Self::filter), module, 0)
        };
        if hook.is_null() {
            let error = std::io::Error::last_os_error();
            tracing::warn!(%error, "Cannot capture system shortcuts");
        }
        Self(hook)
    }

    unsafe extern "system" fn filter(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let key = unsafe { &*(data as *const KBDLLHOOKSTRUCT) };
            if Self::forward_shortcut(key) {
                return 1;
            }
        }
        unsafe { CallNextHookEx(null_mut(), code, message, data) }
    }

    fn forward_shortcut(key: &KBDLLHOOKSTRUCT) -> bool {
        let held = SHORTCUTS.get();
        let modifier = match key.vkCode as u16 {
            VK_LWIN => 1,
            VK_RWIN => 2,
            VK_LMENU => 4,
            VK_RMENU => 8,
            VK_ESCAPE | VK_F10 | VK_SNAPSHOT => 0,
            _ if held == 0 => return false,
            _ => 0,
        };
        let released = key.flags & LLKHF_UP != 0;
        if released {
            SHORTCUTS.set(held & !modifier);
        }
        let window = unsafe { GetForegroundWindow() };
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(window, &mut owner) };
        if owner != unsafe { GetCurrentProcessId() } {
            SHORTCUTS.set(0);
            return false;
        }
        let (message, transition) = match released {
            true => (WM_KEYUP, 3 << 30),
            false => (WM_KEYDOWN, 0),
        };
        let scan = (key.scanCode & 0xff) << 16;
        let extended = (key.flags & LLKHF_EXTENDED) << 24;
        let data = (1 | scan | extended | transition) as LPARAM;
        let sent = unsafe { PostMessageW(window, message, key.vkCode as WPARAM, data) };
        if sent != 0 && !released {
            SHORTCUTS.set(held | modifier);
        }
        sent != 0
    }
}

impl Drop for KeyboardGrab {
    fn drop(&mut self) {
        SHORTCUTS.set(0);
        if !self.0.is_null() {
            unsafe { UnhookWindowsHookEx(self.0) };
        }
    }
}
