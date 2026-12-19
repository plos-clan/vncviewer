use std::error::Error;
use std::os::fd::AsFd;

use tokio::io::unix::AsyncFd;
use tokio::task::JoinHandle;
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::RawWindowHandle;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt, EventMask, MapState};

use super::Wake;

pub(super) struct Mapping(JoinHandle<()>);

impl Drop for Mapping {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Mapping {
    pub(super) fn observe(handle: RawWindowHandle, proxy: &EventLoopProxy<Wake>) -> Option<Self> {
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
        Some(Self(task))
    }

    async fn watch(window: u32, proxy: &EventLoopProxy<Wake>) -> Result<(), Box<dyn Error>> {
        let (connection, _) = x11rb::connect(None)?;
        let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        connection
            .change_window_attributes(window, &mask)?
            .check()?;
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
                Event::UnmapNotify(_) => false,
                Event::MapNotify(_) => true,
                Event::DestroyNotify(_) => return Ok(()),
                _ => continue,
            };
            if proxy.send_event(Wake::Mapped(next)).is_err() {
                return Ok(());
            }
        }
    }
}
