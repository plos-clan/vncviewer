use std::cell::Cell;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Accessibility::{self, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

thread_local! {
    static DIRTY: Cell<bool> = const { Cell::new(true) };
}

pub(super) struct Occlusion {
    hooks: [HWINEVENTHOOK; 5],
    remaining: HRGN,
    cover: HRGN,
}

impl Occlusion {
    pub(super) fn new() -> Self {
        let events = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_REORDER),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        let hooks = events.map(|(first, last)| unsafe {
            Accessibility::SetWinEventHook(
                first,
                last,
                null_mut(),
                Some(Self::changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        });
        Self {
            hooks,
            remaining: unsafe { CreateRectRgn(0, 0, 0, 0) },
            cover: unsafe { CreateRectRgn(0, 0, 0, 0) },
        }
    }

    unsafe extern "system" fn changed(
        _: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        object: i32,
        child: i32,
        _: u32,
        _: u32,
    ) {
        if DIRTY.get() {
            return;
        }
        if event >= EVENT_OBJECT_CREATE && (object != OBJID_WINDOW || child != 0) {
            return;
        }
        if !hwnd.is_null() && unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            return;
        }
        DIRTY.set(true);
        unsafe { PostMessageW(null_mut(), WM_NULL, 0, 0) };
    }

    pub(super) fn update(&self, window: &Window) -> Option<bool> {
        if !DIRTY.replace(false) {
            return None;
        }
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let target = handle.hwnd.get() as HWND;
        if !Self::shown(target) {
            return Some(false);
        }
        if self.remaining.is_null() || self.cover.is_null() {
            return Some(true);
        }
        let origin = window.inner_position().ok()?;
        let size = window.inner_size().cast::<i32>();
        let client = RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + size.width,
            bottom: origin.y + size.height,
        };
        let mut bounds = RECT::default();
        let coverage = Coverage {
            target,
            regions: self,
        };
        let data = (&raw const coverage) as LPARAM;
        unsafe {
            SetRectRgn(self.remaining, 0, 0, 0, 0);
            let monitor: MONITORENUMPROC = Some(Coverage::include_monitor);
            if EnumDisplayMonitors(null_mut(), &client, monitor, data) == 0 {
                return Some(true);
            }
            EnumWindows(Some(Coverage::subtract), data);
            Some(GetRgnBox(self.remaining, &mut bounds) != NULLREGION)
        }
    }

    fn shown(hwnd: HWND) -> bool {
        let mut cloaked = 0u32;
        unsafe {
            if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                return false;
            }
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as _,
                (&raw mut cloaked).cast(),
                size_of_val(&cloaked) as _,
            );
        }
        cloaked == 0
    }

    fn opaque(hwnd: HWND) -> bool {
        let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        let excluded = WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP;
        if style & excluded != 0 || !Self::shown(hwnd) {
            return false;
        }
        if style & WS_EX_LAYERED == 0 {
            return true;
        }
        let mut alpha = 0;
        let mut flags = 0;
        unsafe {
            GetLayeredWindowAttributes(hwnd, null_mut(), &mut alpha, &mut flags) != 0
                && flags & LWA_COLORKEY == 0
                && alpha == u8::MAX
        }
    }

    fn outline(&self, hwnd: HWND) -> bool {
        let mut bounds = RECT::default();
        unsafe {
            if GetWindowRect(hwnd, &mut bounds) == 0 {
                return false;
            }
            if GetWindowRgn(hwnd, self.cover) != ERROR {
                return OffsetRgn(self.cover, bounds.left, bounds.top) != ERROR;
            }
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as _,
                (&raw mut bounds).cast(),
                size_of_val(&bounds) as _,
            );
            SetRectRgn(
                self.cover,
                bounds.left,
                bounds.top,
                bounds.right,
                bounds.bottom,
            ) != 0
        }
    }
}

impl Drop for Occlusion {
    fn drop(&mut self) {
        for hook in self.hooks {
            if !hook.is_null() {
                unsafe { Accessibility::UnhookWinEvent(hook) };
            }
        }
        for region in [self.remaining, self.cover] {
            if !region.is_null() {
                unsafe { DeleteObject(region) };
            }
        }
    }
}

struct Coverage<'a> {
    target: HWND,
    regions: &'a Occlusion,
}

impl Coverage<'_> {
    unsafe extern "system" fn include_monitor(
        _: HMONITOR,
        _: HDC,
        area: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        let coverage = unsafe { &*(data as *const Self) };
        let &Occlusion {
            remaining, cover, ..
        } = coverage.regions;
        let area = unsafe { &*area };
        unsafe {
            SetRectRgn(cover, area.left, area.top, area.right, area.bottom);
            CombineRgn(remaining, remaining, cover, RGN_OR);
        }
        1
    }

    unsafe extern "system" fn subtract(hwnd: HWND, data: LPARAM) -> i32 {
        let coverage = unsafe { &*(data as *const Self) };
        if hwnd == coverage.target {
            return 0;
        }
        let regions = coverage.regions;
        if !Occlusion::opaque(hwnd) || !regions.outline(hwnd) {
            return 1;
        }
        let remaining = regions.remaining;
        let result = unsafe { CombineRgn(remaining, remaining, regions.cover, RGN_DIFF) };
        i32::from(result != NULLREGION)
    }
}
