mod clipboard;
mod layout;
#[cfg(windows)]
mod shortcuts;
#[cfg(windows)]
mod visibility;
#[cfg(target_os = "linux")]
mod x11;

use std::error::Error;
use std::sync::Arc;
use std::time::Instant;

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceId, WindowEvent};
use winit::event_loop::OwnedDisplayHandle;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
#[cfg(any(windows, target_os = "linux"))]
use winit::raw_window_handle::HasWindowHandle;
use winit::window::{Window as NativeWindow, WindowId};

pub(crate) use clipboard::Clipboard;
pub(crate) use layout::Layout;
#[cfg(windows)]
pub(crate) use shortcuts::KeyboardGrab;

pub(crate) trait EventHandler {
    fn draw(&mut self, window: &mut Window);
    fn input(&mut self, window: &Window, event: &WindowEvent);
    fn flush_input(&mut self) -> Option<Instant>;
    fn clipboard_changed(&mut self);
    fn set_visible(&mut self, visible: bool);
}

pub(crate) type WakeProxy = EventLoopProxy<Wake>;

pub(crate) enum Wake {
    Frame,
    Input,
    Clipboard,
    Repaint(Instant),
    #[cfg(target_os = "linux")]
    Mapped(bool),
}

pub(crate) struct Window {
    #[cfg(any(windows, target_os = "linux"))]
    _clipboard: Option<clipboard::Listener>,
    #[cfg(target_os = "linux")]
    mapping: Option<x11::Mapping>,
    pub(crate) display: OwnedDisplayHandle,
    pub(crate) native: Arc<NativeWindow>,
    pub(crate) proxy: WakeProxy,
    pub(crate) size: PhysicalSize<u32>,
    pub(crate) pointer: Option<(DeviceId, PhysicalPosition<f64>)>,
    layout: Layout,
    pub(crate) repaint_ui: bool,
}

impl Window {
    fn open(
        event_loop: &ActiveEventLoop,
        proxy: WakeProxy,
        initial: LogicalSize<u32>,
    ) -> Result<Self, Box<dyn Error>> {
        let native = Arc::new(event_loop.create_window(Layout::attributes(initial))?);
        #[cfg(any(windows, target_os = "linux"))]
        let handle = native.window_handle()?.as_raw();
        Ok(Self {
            #[cfg(any(windows, target_os = "linux"))]
            _clipboard: clipboard::Listener::start(handle, &proxy),
            #[cfg(target_os = "linux")]
            mapping: x11::Mapping::observe(handle, &proxy),
            display: event_loop.owned_display_handle(),
            size: native.inner_size(),
            native,
            proxy,
            pointer: None,
            layout: Layout::Fixed(initial),
            repaint_ui: true,
        })
    }

    pub(crate) fn set_layout(&mut self, layout: Layout) {
        if self.layout != layout {
            self.layout = layout;
            self.resize(layout.apply(&self.native));
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if self.size == size {
            return;
        }
        self.size = size;
        self.repaint_ui = true;
        self.native.request_redraw();
    }
}

struct Running<H> {
    handler: H,
    #[cfg(windows)]
    occlusion: visibility::Occlusion,
    window: Window,
    covered: bool,
    mapped: bool,
    repaint: Option<Instant>,
}

impl<H: EventHandler> Running<H> {
    fn visibility(&mut self, mapped: bool, covered: bool) {
        let was_visible = self.mapped && !self.covered;
        self.mapped = mapped;
        self.covered = covered;
        let visible = mapped && !covered;
        if visible == was_visible {
            return;
        }
        self.handler.set_visible(visible);
        if visible {
            self.window.native.request_redraw();
        }
    }

    fn redraw(&mut self) {
        let window = &mut self.window;
        if !self.mapped || self.covered {
            return;
        }
        if window.size.width == 0 || window.size.height == 0 {
            return;
        }
        self.handler.flush_input();
        self.handler.draw(window);
        window.repaint_ui = false;
    }
}

enum Lifecycle<Init, App> {
    Starting(Init),
    Active(App),
    Closed,
}

impl<F, H> ApplicationHandler<Wake> for Lifecycle<F, Running<H>>
where
    F: FnOnce(&ActiveEventLoop) -> Running<H>,
    H: EventHandler,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        *self = match std::mem::replace(self, Self::Closed) {
            Self::Starting(initialize) => Self::Active(initialize(event_loop)),
            state => state,
        };
    }

    #[cfg(target_os = "linux")]
    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let Self::Active(app) = self
            && let Some(x11) = &mut app.window.mapping
        {
            x11.device(id, event);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window: WindowId,
        event: WindowEvent,
    ) {
        let Self::Active(app) = self else { return };
        #[cfg(target_os = "linux")]
        if let Some(x11) = &mut app.window.mapping
            && x11.wheel_release(&event)
        {
            return;
        }
        match event {
            WindowEvent::CursorMoved {
                device_id,
                position,
            } => {
                app.window.pointer = Some((device_id, position));
            }
            WindowEvent::CursorLeft { .. } => app.window.pointer = None,
            _ => {}
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::RedrawRequested => app.redraw(),
            WindowEvent::Occluded(covered) => app.visibility(app.mapped, covered),
            WindowEvent::Resized(size) => app.window.resize(size),
            _ => app.handler.input(&app.window, &event),
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, wake: Wake) {
        let Self::Active(app) = self else { return };
        match wake {
            Wake::Input => {
                app.handler.flush_input();
            }
            Wake::Clipboard => app.handler.clipboard_changed(),
            #[cfg(target_os = "linux")]
            Wake::Mapped(mapped) => app.visibility(mapped, app.covered),
            Wake::Frame => app.window.native.request_redraw(),
            Wake::Repaint(at) => {
                app.repaint = Some(app.repaint.map_or(at, |pending| pending.min(at)));
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Self::Active(app) = self else { return };
        let input = app.handler.flush_input();
        if app.repaint.is_some_and(|at| at <= Instant::now()) {
            app.repaint = None;
            app.window.repaint_ui = true;
            app.window.native.request_redraw();
        }
        let deadline = input.into_iter().chain(app.repaint).min();
        let flow = deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        event_loop.set_control_flow(flow);
        #[cfg(windows)]
        if let Some(visible) = app.occlusion.update(&app.window.native) {
            app.visibility(app.mapped, !visible);
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        *self = Self::Closed;
    }
}

pub(crate) fn run<H, F>(initial: LogicalSize<u32>, create: F)
where
    H: EventHandler,
    F: FnOnce(&Window) -> H,
{
    let mut builder = EventLoop::with_user_event();
    #[cfg(windows)]
    clipboard::Listener::install(&mut builder);
    let event_loop = builder.build().expect("event loop");
    let proxy = event_loop.create_proxy();
    let initialize = move |event_loop: &ActiveEventLoop| {
        let window = Window::open(event_loop, proxy, initial).expect("open window");
        window.native.request_redraw();
        Running {
            handler: create(&window),
            #[cfg(windows)]
            occlusion: visibility::Occlusion::new(),
            window,
            mapped: true,
            repaint: None,
            covered: false,
        }
    };
    let mut runner = Lifecycle::Starting(initialize);
    event_loop.run_app(&mut runner).expect("run viewer");
}
