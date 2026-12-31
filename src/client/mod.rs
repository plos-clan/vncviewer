mod clipboard;
mod connect;
mod edit;
mod keys;
mod pointer;
mod session;

use std::time::Instant;

use winit::event::WindowEvent;
use winit::window::Fullscreen::Borderless;

use self::connect::ConnectForm;
use self::session::{Action, Route, VncSession};
use crate::gui::Gui;
use crate::render::Painter;
use crate::window::{self, EventHandler, Layout, Window};

pub(crate) struct Stage {
    gui: Option<Gui>,
    painter: Painter,
    form: ConnectForm,
    session: Option<VncSession>,
}

impl Stage {
    pub(crate) fn run() {
        let ctx = Gui::context();
        let mut form = ConnectForm::default();
        let mut size = None;
        let output = ctx.run_ui(Default::default(), |ui| size = Some(form.show(ui).size));
        let Some(size) = size else { return };
        let seed = (ctx, output.textures_delta);
        window::run(size, move |window| {
            let painter = Painter::new(window.native.clone()).expect("software surface");
            let gui = Some(Gui::new(window, Some(seed)));
            Self {
                gui,
                painter,
                form,
                session: None,
            }
        });
    }

    fn draw_form(&mut self, window: &mut Window) {
        let gui = self.gui.get_or_insert_with(|| Gui::new(window, None));
        let form = gui.run(window, |ui| self.form.show(ui));
        let request = form.and_then(|form| {
            window.set_layout(Layout::Fixed(form.size));
            form.request
        });
        self.painter
            .paint(window.size.into(), None, Some(&gui.layer));
        let Some(request) = request else { return };
        self.hide(window);
        let proxy = window.proxy.clone();
        let connection = request.open(move || {
            let _ = proxy.send_event(window::Wake::Frame);
        });
        self.session = Some(VncSession::new(connection, window));
    }

    fn hide(&mut self, window: &Window) {
        if self.gui.take().is_some() {
            window.native.set_ime_allowed(false);
            window.native.set_cursor(winit::window::CursorIcon::Default);
        }
    }

    fn apply(&mut self, action: Action, window: &Window) {
        let fullscreen = match action {
            Action::None => return,
            Action::Disconnect => {
                self.session = None;
                self.hide(window);
                window.native.request_redraw();
                None
            }
            Action::Fullscreen(enabled) => enabled.then_some(Borderless(None)),
        };
        window.native.set_fullscreen(fullscreen);
    }
}

impl EventHandler for Stage {
    fn draw(&mut self, window: &mut Window) {
        let Some(session) = &mut self.session else {
            return self.draw_form(window);
        };
        let desktop = session.present(window);
        let mut action = Action::None;
        if session.local() {
            let gui = self.gui.get_or_insert_with(|| Gui::new(window, None));
            action = gui.run(window, |ui| session.show(ui)).unwrap_or_default();
            if !session.local() {
                self.hide(window);
            }
        } else if desktop.is_none() {
            return;
        }
        let layer = self.gui.as_ref().map(|g| &g.layer);
        self.painter.paint(window.size.into(), desktop, layer);
        self.apply(action, window);
    }

    fn input(&mut self, window: &Window, event: &WindowEvent) {
        if matches!(event, WindowEvent::Focused(false)) {
            self.form.pressed = None;
        }
        let route = self.session.as_mut().map(|s| s.input(window, event));
        match route.unwrap_or(Route::Local) {
            Route::Desktop => return,
            Route::Menu(position) => {
                let mut gui = Gui::new(window, None);
                *position = Some(gui.anchor(window));
                self.gui = Some(gui);
                return window.native.request_redraw();
            }
            Route::Local => {}
        }
        if let Some(gui) = &mut self.gui {
            gui.input(window, event);
        }
    }

    fn flush_input(&mut self) -> Option<Instant> {
        self.session.as_mut()?.flush()
    }

    fn clipboard_changed(&mut self) {
        if let Some(session) = &mut self.session {
            session.clipboard.refresh();
        }
    }

    fn set_visible(&mut self, visible: bool) {
        if let Some(session) = &mut self.session {
            session.set_visible(visible);
        } else if !visible {
            self.form.pressed = None;
        }
    }
}
