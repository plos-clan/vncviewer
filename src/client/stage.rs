use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::window::Fullscreen;

use super::connect::ConnectForm;
use super::session::{Action, VncSession};
use crate::gui::Gui;
use crate::window::{self, EventHandler, Layout, Window};

pub(crate) struct Stage {
    gui: Gui,
    connect_form: ConnectForm,
    vnc: Option<VncSession>,
}

impl Stage {
    pub(crate) fn run() {
        let ctx = Gui::context();
        let mut connect_form = ConnectForm::default();
        let mut size = LogicalSize::default();
        let output = ctx.run_ui(Default::default(), |ui| {
            size = connect_form.show(ui).0;
        });
        window::run(size, move |window| Self {
            gui: Gui::new(window, ctx, output.textures_delta),
            connect_form,
            vnc: None,
        });
    }

    fn draw_form(&mut self, window: &mut Window) {
        let (size, request) = self
            .gui
            .run_ui(window, None, |ui| self.connect_form.show(ui));
        window.set_layout(Layout::Fixed(size));
        let Some(request) = request else { return };
        let proxy = window.proxy.clone();
        let connection = request.open(move || {
            let _ = proxy.send_event(window::Wake::Frame);
        });
        self.vnc = Some(VncSession::new(connection, &self.gui.ctx));
    }
}

impl EventHandler for Stage {
    fn draw(&mut self, window: &mut Window) {
        let Some(session) = &mut self.vnc else {
            return self.draw_form(window);
        };
        let desktop = session.present(window);
        let action = self.gui.run_ui(window, desktop, |ui| session.show(ui));
        let fullscreen = match action {
            Action::None => return,
            Action::Disconnect => {
                self.vnc = None;
                window.native.request_redraw();
                None
            }
            Action::Fullscreen(enabled) => enabled.then_some(Fullscreen::Borderless(None)),
        };
        window.native.set_fullscreen(fullscreen);
    }

    fn input(&mut self, window: &Window, event: &WindowEvent) {
        if let Some(session) = &mut self.vnc
            && session.input(&self.gui.ctx, event)
        {
            return;
        }
        self.gui.input(window, event, |ctx, event| {
            self.vnc.as_mut().is_some_and(|vnc| vnc.pointer(ctx, event))
        });
    }

    fn flush_input(&mut self) {
        if let Some(session) = &mut self.vnc {
            session.connection.input.flush_samples();
        }
    }

    fn set_visible(&mut self, visible: bool) {
        if let Some(session) = &mut self.vnc {
            session.connection.set_visible(visible);
        } else if !visible {
            self.connect_form.target = None;
        }
    }
}
