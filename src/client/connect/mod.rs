mod book;

use std::num::NonZeroU16;

use egui::{ComboBox, Popup, Ui};
use winit::dpi::LogicalSize;

use super::edit::{Editor, Field};
use crate::rfb::{ConnectionRequest, Credentials, PictureMode, Target};
use book::AddressBook;

const CONNECT_FORM_WIDTH: f32 = 300.0;

pub(super) struct FormOutput {
    pub(super) size: LogicalSize<u32>,
    pub(super) request: Option<ConnectionRequest>,
}

#[derive(Default)]
pub(super) struct ConnectForm {
    editor: Editor,
    book: AddressBook,
    pub(super) pressed: Option<Target>,
}

impl ConnectForm {
    fn endpoint_fields(&mut self, ui: &mut Ui) {
        let port_width = 82.0;
        let spacing = ui.spacing().item_spacing.x;
        let address_width = ui.available_width() - port_width - spacing;
        let current = &mut self.book.current;
        let mut field = |width, kind, value: &mut String| {
            ui.vertical(|ui| {
                ui.set_width(width);
                self.editor.edit_field(ui, kind, value)
            })
            .inner
        };
        field(address_width, Field::Address, &mut current.address);
        let port = field(port_width, Field::Port, &mut current.port);
        if port.changed() {
            current.port.retain(|c| c.is_ascii_digit());
        }
    }

    fn picture_quality(&mut self, ui: &mut Ui) {
        use PictureMode::{Balanced, Lossless, LowBandwidth};
        let caption = |mode| match mode {
            Balanced => "Balanced",
            LowBandwidth => "Low bandwidth",
            Lossless => "Lossless",
        };
        let label = ui.label("Picture quality");
        let picture = &mut self.book.current.picture;
        let picker = ComboBox::from_id_salt("picture_quality")
            .width(ui.available_width())
            .selected_text(caption(*picture));
        let mut choice = |ui: &mut Ui, mode| {
            let row = ui.selectable_value(picture, mode, caption(mode));
            if ui.is_sizing_pass() && mode == *picture {
                row.request_focus();
            }
            row.clicked()
        };
        let menu = picker.show_ui(ui, |ui| {
            let modes = [Balanced, LowBandwidth, Lossless];
            let clicked = modes.into_iter().any(|mode| choice(ui, mode));
            if clicked {
                ui.close();
            }
            clicked
        });
        let response = menu.response.labelled_by(label.id);
        if menu.inner == Some(true) {
            response.request_focus();
        }
    }

    fn fields(&mut self, ui: &mut Ui) {
        let current = &mut self.book.current;
        let hint = if current.name.is_empty() {
            current.default_name()
        } else {
            String::new()
        };
        self.editor
            .edit_field(ui, Field::Name(&hint), &mut current.name);
        ui.add_space(4.0);
        ui.horizontal(|ui| self.endpoint_fields(ui));
        ui.add_space(4.0);
        self.picture_quality(ui);
        ui.add_space(4.0);
        let current = &mut self.book.current;
        self.editor
            .edit_field(ui, Field::Username, &mut current.username);
        ui.add_space(4.0);
        self.editor
            .edit_field(ui, Field::Password, &mut current.password);
        ui.add_space(4.0);
    }

    pub(super) fn show(&mut self, ui: &mut Ui) -> FormOutput {
        let frame = egui::Frame::central_panel(ui.style());
        let form = frame.show(ui, |ui| self.ui(ui));
        let size = form.response.rect.size().ceil();
        FormOutput {
            size: LogicalSize::new(size.x as u32, size.y as u32),
            request: form.inner,
        }
    }

    fn ui(&mut self, ui: &mut Ui) -> Option<ConnectionRequest> {
        let composing = self.editor.begin(ui);
        let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
        let submit = enter && !Popup::is_any_open(ui.ctx());
        ui.vertical(|ui| {
            ui.set_width(CONNECT_FORM_WIDTH);
            self.address_book(ui);
            self.fields(ui);
            let idle = ui.memory(|memory| memory.focused().is_none());
            let submit = submit && idle && !Popup::is_any_open(ui.ctx());
            self.submit_button(ui, submit, composing)
        })
        .inner
    }

    fn pick_profile(&mut self, ui: &mut Ui, width: f32) {
        let selection = self.book.selection();
        let mut selected = selection.map(|(index, _)| index);
        let current = selection.map(|(_, entry)| entry.caption());
        let caption = current.unwrap_or_else(|| "New connection".into());
        let picker = ComboBox::from_id_salt("address_book").width(width);
        picker.selected_text(caption).show_ui(ui, |ui| {
            ui.selectable_value(&mut selected, None, "New connection");
            for (index, caption) in self.book.captions().enumerate() {
                ui.selectable_value(&mut selected, Some(index), caption);
            }
        });
        self.book.select(selected);
    }

    fn address_book(&mut self, ui: &mut Ui) {
        ui.label("Address Book");
        let delete = ui.horizontal(|ui| {
            let side = ui.spacing().interact_size.y;
            let width = ui.available_width() - side - ui.spacing().item_spacing.x;
            self.pick_profile(ui, width);
            let button = egui::Button::new("×").min_size(egui::Vec2::splat(side));
            ui.add_enabled(self.book.selection().is_some(), button)
                .on_hover_text("Delete")
                .clicked()
        });
        if delete.inner {
            self.book.delete();
            self.book.persist();
        }
        ui.add_space(4.0);
    }

    fn submit_button(
        &mut self,
        ui: &mut Ui,
        submit: bool,
        composing: bool,
    ) -> Option<ConnectionRequest> {
        let (address, port, _) = self.book.current.endpoint();
        let port = port
            .parse::<NonZeroU16>()
            .ok()
            .filter(|_| !composing && !address.is_empty());
        let height = ui.spacing().interact_size.y + 4.0;
        let rename_pending = self.book.renamed();
        let label = if rename_pending { "Save" } else { "Connect" };
        let size = egui::vec2(ui.available_width(), height);
        let button = egui::Button::new(label).min_size(size);
        let response = ui.add_enabled(port.is_some(), button);
        let pending = self.pressed.take();
        let port = port?;
        let pending = pending.filter(|t| t.matches(address, port));
        let (focused, started, held) = ui.input(|input| {
            let pointer = &input.pointer;
            let active = pointer.primary_down() && pointer.could_any_button_be_click();
            (input.focused, pointer.primary_pressed(), active)
        });
        if !focused {
            return None;
        }
        let armed = started || pending.is_some();
        if !submit && !response.clicked() {
            let down = held && response.is_pointer_button_down_on();
            if !rename_pending && down && armed {
                let target = pending.unwrap_or_else(|| Target::preconnect(address, port));
                self.pressed = Some(target);
            }
            return None;
        }
        let mouse = response.clicked_by(egui::PointerButton::Primary);
        if mouse && !armed && !rename_pending {
            return None;
        }
        if self.book.remember() {
            self.book.persist();
        }
        if rename_pending {
            return None;
        }

        let profile = &self.book.current;
        let value = |text: &String| (!text.is_empty()).then(|| text.clone());
        let credentials = Credentials {
            username: value(&profile.username),
            password: value(&profile.password),
        };
        let target = pending.unwrap_or_else(|| Target::new(&profile.address, port));
        let request = ConnectionRequest {
            target,
            credentials,
            picture: profile.picture,
        };
        Some(request)
    }
}
