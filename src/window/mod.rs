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
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
#[cfg(target_os = "linux")]
use winit::raw_window_handle::HasWindowHandle;
use winit::window::{Window as NativeWindow, WindowId};

pub(crate) use layout::Layout;
#[cfg(windows)]
pub(crate) use shortcuts::KeyboardGrab;

pub(crate) trait EventHandler {
    fn draw(&mut self, window: &mut Window);
    fn input(&mut self, window: &Window, event: &WindowEvent);
    fn flush_input(&mut self);
    fn set_visible(&mut self, visible: bool);
}

pub(crate) enum Wake {
    Frame,
    Repaint(Instant),
    #[cfg(target_os = "linux")]
    Mapped(bool),
}

pub(crate) struct Window {
    #[cfg(target_os = "linux")]
    _mapping: Option<x11::Mapping>,
    pub(crate) native: Arc<NativeWindow>,
    pub(crate) proxy: EventLoopProxy<Wake>,
    pub(crate) size: PhysicalSize<u32>,
    layout: Layout,
}

impl Window {
    fn open(
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<Wake>,
        initial: LogicalSize<u32>,
    ) -> Result<Self, Box<dyn Error>> {
        let native = Arc::new(event_loop.create_window(Layout::attributes(initial))?);
        #[cfg(target_os = "linux")]
        let handle = native.window_handle()?.as_raw();
        Ok(Self {
            #[cfg(target_os = "linux")]
            _mapping: x11::Mapping::observe(handle, &proxy),
            size: native.inner_size(),
            native,
            proxy,
            layout: Layout::Fixed(initial),
        })
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if self.size == size {
            return;
        }
        self.size = size;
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

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Self::Active(app) = self else { return };
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::RedrawRequested => app.redraw(),
            WindowEvent::Occluded(covered) => app.visibility(app.mapped, covered),
            WindowEvent::Resized(size) => app.window.resize(size),
            _ => app.handler.input(&app.window, &event),
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        let Self::Active(app) = self else { return };
        let deadline = match wake {
            #[cfg(target_os = "linux")]
            Wake::Mapped(mapped) => return app.visibility(mapped, app.covered),
            Wake::Repaint(deadline) if deadline > Instant::now() => deadline,
            Wake::Frame | Wake::Repaint(_) => return app.window.native.request_redraw(),
        };
        let pending = event_loop.control_flow();
        if !matches!(pending, ControlFlow::WaitUntil(at) if at <= deadline) {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && let Self::Active(app) = self
        {
            event_loop.set_control_flow(ControlFlow::Wait);
            app.window.native.request_redraw();
        }
    }

    fn about_to_wait(&mut self, _: &ActiveEventLoop) {
        let Self::Active(app) = self else { return };
        app.handler.flush_input();
        #[cfg(windows)]
        if let Some(visible) = app.occlusion.update(&app.window.native) {
            app.visibility(app.mapped, !visible);
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        *self = Self::Closed;
    }
}

pub(crate) fn run<H: EventHandler>(initial: LogicalSize<u32>, create: impl FnOnce(&Window) -> H) {
    let event_loop = EventLoop::with_user_event().build().expect("event loop");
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
            covered: false,
        }
    };
    let mut runner = Lifecycle::Starting(initialize);
    event_loop.run_app(&mut runner).expect("run viewer");
}
