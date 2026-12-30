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
    pub(super) target: Option<Target>,
}

impl ConnectForm {
    fn endpoint_fields(&mut self, ui: &mut Ui) -> bool {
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
        let address = field(address_width, Field::Address, &mut current.address);
        let port = field(port_width, Field::Port, &mut current.port);
        if port.changed() {
            current.port.retain(|c| c.is_ascii_digit());
        }
        let editing = address.has_focus() || port.has_focus();
        !editing && (address.lost_focus() || port.lost_focus())
    }

    fn picture_quality(&mut self, ui: &mut Ui) -> egui::Response {
        use PictureMode::{Balanced, Lossless, LowBandwidth};
        let caption = |mode| match mode {
            Balanced => "Balanced",
            LowBandwidth => "Low bandwidth",
            Lossless => "Lossless",
        };
        let label = ui.label("Picture quality");
        let picture = &mut self.book.current.picture;
        let selected = *picture;
        let picker = ComboBox::from_id_salt("picture_quality")
            .width(ui.available_width())
            .selected_text(caption(selected));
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
        let mut response = menu.response.labelled_by(label.id);
        if menu.inner == Some(true) {
            response.request_focus();
        }
        if *picture != selected {
            response.mark_changed();
        }
        response
    }

    fn fields(&mut self, ui: &mut Ui) -> bool {
        let current = &mut self.book.current;
        let hint = if current.name.is_empty() {
            current.default_name()
        } else {
            String::new()
        };
        self.editor
            .edit_field(ui, Field::Name(&hint), &mut current.name);
        ui.add_space(4.0);
        let endpoint = ui.horizontal(|ui| self.endpoint_fields(ui)).inner;
        ui.add_space(4.0);
        let picture = self.picture_quality(ui);
        ui.add_space(4.0);
        let current = &mut self.book.current;
        let user = self
            .editor
            .edit_field(ui, Field::Username, &mut current.username);
        ui.add_space(4.0);
        let password = self
            .editor
            .edit_field(ui, Field::Password, &mut current.password);
        ui.add_space(4.0);
        let credentials = user.gained_focus() || password.gained_focus();
        credentials || picture.gained_focus() || endpoint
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
            let chosen = self.address_book(ui);
            let preparing = self.fields(ui);
            if !composing {
                self.update_target(preparing || chosen);
            }
            let idle = ui.memory(|memory| memory.focused().is_none());
            let submit = submit && idle && !Popup::is_any_open(ui.ctx());
            self.submit_button(ui, submit, composing)
        })
        .inner
    }

    fn update_target(&mut self, prepare: bool) {
        let (address, port, _) = self.book.current.endpoint();
        let parsed = port
            .parse::<NonZeroU16>()
            .ok()
            .filter(|_| !address.is_empty());
        let Some(port) = parsed else {
            self.target = None;
            return;
        };
        let unchanged = self
            .target
            .as_ref()
            .is_some_and(|t| t.matches(address, port));
        if !unchanged {
            self.target = Some(Target::new(address, port));
        }
        if prepare && let Some(target) = &mut self.target {
            target.prepare();
        }
    }

    fn pick_profile(&mut self, ui: &mut Ui, width: f32) -> bool {
        let selection = self.book.selection();
        let mut selected = selection.map(|(index, _)| index);
        let current = selection.map(|(_, entry)| entry.caption());
        let caption = current.unwrap_or_else(|| "New connection".into());
        let picker = ComboBox::from_id_salt("address_book").width(width);
        let mut chosen = false;
        picker.selected_text(caption).show_ui(ui, |ui| {
            ui.selectable_value(&mut selected, None, "New connection");
            for (index, caption) in self.book.captions().enumerate() {
                let choice = ui.selectable_value(&mut selected, Some(index), caption);
                chosen |= choice.clicked();
            }
        });
        if self.book.select(selected) {
            self.target = None;
        }
        chosen
    }

    fn address_book(&mut self, ui: &mut Ui) -> bool {
        ui.label("Address Book");
        let mut chosen = false;
        let delete = ui.horizontal(|ui| {
            let side = ui.spacing().interact_size.y;
            let width = ui.available_width() - side - ui.spacing().item_spacing.x;
            chosen = self.pick_profile(ui, width);
            let button = egui::Button::new("×").min_size(egui::Vec2::splat(side));
            ui.add_enabled(self.book.selection().is_some(), button)
                .on_hover_text("Delete")
                .clicked()
        });
        if delete.inner {
            self.target = None;
            self.book.delete();
            self.book.persist();
        }
        ui.add_space(4.0);
        chosen && !delete.inner
    }

    fn submit_button(
        &mut self,
        ui: &mut Ui,
        submit: bool,
        composing: bool,
    ) -> Option<ConnectionRequest> {
        let can_connect = !composing && self.target.is_some();
        let height = ui.spacing().interact_size.y + 4.0;
        let rename_pending = self.book.renamed();
        let label = if rename_pending { "Save" } else { "Connect" };
        let size = egui::vec2(ui.available_width(), height);
        let button = egui::Button::new(label).min_size(size);
        let response = ui.add_enabled(can_connect, button);
        let preparing = response.gained_focus() || response.is_pointer_button_down_on();
        if !can_connect {
            return None;
        }
        if !rename_pending
            && preparing
            && let Some(target) = &mut self.target
        {
            target.prepare();
        }
        if !response.clicked() && !submit {
            return None;
        }
        let target = self.target.take()?;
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
        let request = ConnectionRequest {
            target,
            credentials,
            picture: profile.picture,
        };
        Some(request)
    }
}
