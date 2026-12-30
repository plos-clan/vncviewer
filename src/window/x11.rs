use std::error::Error;
use std::os::fd::AsFd;

use tokio::io::unix::AsyncFd;
use tokio::task::JoinHandle;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::raw_window_handle::RawWindowHandle;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{self, ConnectionExt, EventMask, MapState};

use super::{Wake, WakeProxy};

pub(super) struct Mapping {
    task: JoinHandle<()>,
    release: Option<(DeviceId, MouseScrollDelta)>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mapping {
    pub(super) fn observe(handle: RawWindowHandle, proxy: &WakeProxy) -> Option<Self> {
        let RawWindowHandle::Xlib(handle) = handle else {
            return None;
        };
        let window = handle.window as u32;
        let proxy = proxy.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = Self::watch(window, &proxy).await {
                let _ = proxy.send_event(Wake::Mapped(true));
                tracing::warn!(%error, "X11 mapping notifications stopped");
            }
        });
        Some(Self {
            task,
            release: None,
        })
    }

    pub(super) fn device(&mut self, id: DeviceId, event: DeviceEvent) {
        self.release = None;
        let DeviceEvent::Button {
            button,
            state: ElementState::Released,
        } = event
        else {
            return;
        };
        let (x, y) = match button {
            4 => (0.0, 1.0),
            5 => (0.0, -1.0),
            6 => (1.0, 0.0),
            7 => (-1.0, 0.0),
            _ => return,
        };
        self.release = Some((id, MouseScrollDelta::LineDelta(x, y)));
    }

    pub(super) fn wheel_release(&mut self, event: &WindowEvent) -> bool {
        if matches!(event, WindowEvent::ModifiersChanged(_)) {
            return false;
        }
        let release = self.release.take();
        match *event {
            WindowEvent::MouseWheel {
                device_id, delta, ..
            } => release == Some((device_id, delta)),
            _ => false,
        }
    }

    fn clipboard(
        connection: &x11rb::rust_connection::RustConnection,
        window: u32,
    ) -> Result<(), Box<dyn Error>> {
        connection.xfixes_query_version(1, 0)?.reply()?;
        let atom = connection.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
        let mask = SelectionEventMask::SET_SELECTION_OWNER;
        connection
            .xfixes_select_selection_input(window, atom, mask)?
            .check()?;
        Ok(())
    }

    async fn watch(window: u32, proxy: &WakeProxy) -> Result<(), Box<dyn Error>> {
        let (connection, _) = x11rb::connect(None)?;
        let changes = xproto::ChangeWindowAttributesAux::new();
        let mask = changes.event_mask(EventMask::STRUCTURE_NOTIFY);
        connection
            .change_window_attributes(window, &mask)?
            .check()?;
        if let Err(error) = Self::clipboard(&connection, window) {
            tracing::debug!(%error, "XFixes clipboard notifications unavailable");
        }
        let state = connection.get_window_attributes(window)?.reply()?;
        let mapped = state.map_state == MapState::VIEWABLE;
        let _ = proxy.send_event(Wake::Mapped(mapped));
        let socket = unsafe { AsyncFd::register(connection.stream().as_fd()) };
        let socket = socket.map_err(std::io::Error::from)?;
        loop {
            let Some(event) = connection.poll_for_event()? else {
                socket.readable().await?.clear_ready();
                continue;
            };
            let next = match event {
                Event::UnmapNotify(_) => Wake::Mapped(false),
                Event::MapNotify(_) => Wake::Mapped(true),
                Event::XfixesSelectionNotify(_) => Wake::Clipboard,
                Event::DestroyNotify(_) => return Ok(()),
                _ => continue,
            };
            if proxy.send_event(next).is_err() {
                return Ok(());
            }
        }
    }
}
