use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize, Size};
use winit::monitor::MonitorHandle;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;
#[cfg(windows)]
use winit::platform::windows::{MonitorHandleExtWindows, WindowAttributesExtWindows};
use winit::window::{WindowAttributes, WindowButtons};

use super::{NativeWindow, Window};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    Fixed(LogicalSize<u32>),
    Desktop(PhysicalSize<u32>),
}

impl Layout {
    pub(super) fn attributes(size: LogicalSize<u32>) -> WindowAttributes {
        let attributes = NativeWindow::default_attributes()
            .with_title("VNC Viewer")
            .with_inner_size(size)
            .with_min_inner_size(size)
            .with_max_inner_size(size)
            .with_enabled_buttons(WindowButtons::CLOSE | WindowButtons::MINIMIZE);
        #[cfg(target_os = "linux")]
        let attributes = attributes.with_name("vncviewer", "vncviewer");
        #[cfg(windows)]
        let attributes = attributes.with_class_name("VNCVIEWER");
        attributes
    }
}

struct WorkArea {
    origin: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
}

impl From<MonitorHandle> for WorkArea {
    fn from(monitor: MonitorHandle) -> Self {
        #[cfg(windows)]
        if let Some(area) = Self::work_rect(&monitor) {
            return area;
        }
        Self {
            origin: monitor.position(),
            size: monitor.size(),
        }
    }
}

impl WorkArea {
    #[cfg(windows)]
    fn work_rect(monitor: &MonitorHandle) -> Option<Self> {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};

        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } == 0 {
            return None;
        }
        let rect = info.rcWork;
        let width = (rect.right - rect.left) as u32;
        let height = (rect.bottom - rect.top) as u32;
        Some(Self {
            origin: PhysicalPosition::new(rect.left, rect.top),
            size: PhysicalSize::new(width, height),
        })
    }

    fn fit(&self, window: &NativeWindow, image: PhysicalSize<u32>) -> PhysicalSize<u32> {
        let inner = window.inner_size();
        let outer = window.outer_size();
        let border = outer.width.saturating_sub(inner.width);
        let title = outer.height.saturating_sub(inner.height);
        let width = self.size.width.saturating_sub(border);
        let height = self.size.height.saturating_sub(title);
        let horizontal = width as f64 / image.width as f64;
        let vertical = height as f64 / image.height as f64;
        let scale = horizontal.min(vertical).min(1.0);
        let scaled = |n: u32| ((n as f64 * scale).round() as u32).max(1);
        let size = PhysicalSize::new(scaled(image.width), scaled(image.height));
        if let Ok(position) = window.outer_position() {
            let right = self.origin.x + width.saturating_sub(size.width) as i32;
            let bottom = self.origin.y + height.saturating_sub(size.height) as i32;
            let x = position.x.clamp(self.origin.x, right);
            let y = position.y.clamp(self.origin.y, bottom);
            let fitted = PhysicalPosition::new(x, y);
            if position != fitted {
                window.set_outer_position(fitted);
            }
        }
        size
    }
}

impl Window {
    pub(crate) fn set_layout(&mut self, layout: Layout) {
        if self.layout == layout {
            return;
        }
        self.layout = layout;
        let native = &self.native;
        let size = match layout {
            Layout::Fixed(size) => {
                native.set_maximized(false);
                let buttons = WindowButtons::CLOSE | WindowButtons::MINIMIZE;
                native.set_enabled_buttons(buttons);
                native.set_min_inner_size(Some(size));
                native.set_max_inner_size(Some(size));
                size.into()
            }
            Layout::Desktop(size) => {
                native.set_enabled_buttons(WindowButtons::all());
                native.set_min_inner_size(None::<Size>);
                native.set_max_inner_size(None::<Size>);
                let work = native.current_monitor().map(WorkArea::from);
                let fitted = work.map_or(size, |area| area.fit(native, size));
                Size::Physical(fitted)
            }
        };
        let actual = native
            .request_inner_size(size)
            .unwrap_or_else(|| native.inner_size());
        self.resize(actual);
    }
}
