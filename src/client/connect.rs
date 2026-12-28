use std::num::NonZeroU16;

use super::edit::{Editor, Field};
use crate::rfb::{ConnectionRequest, Credentials, PictureMode, Target};
use KeyringError::{NoDefaultStore, NoEntry};
use egui::{ComboBox, Popup, Ui};
use keyring_core::{Entry, Error as KeyringError};
use serde::{Deserialize, Serialize};
use winit::dpi::LogicalSize;

const CONNECT_FORM_WIDTH: f32 = 300.0;
const CREDENTIAL_SERVICE: &str = "vncviewer.connect_form";

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
struct ConnectionProfile {
    name: String,
    address: String,
    port: String,
    username: String,
    password: String,
    #[serde(default)]
    picture: PictureMode,
}

impl PictureMode {
    fn caption(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::LowBandwidth => "Low bandwidth",
            Self::Lossless => "Lossless",
        }
    }

    fn choices(&mut self, ui: &mut Ui) -> bool {
        for mode in [Self::Balanced, Self::LowBandwidth, Self::Lossless] {
            let row = ui.selectable_value(self, mode, mode.caption());
            if ui.is_sizing_pass() && mode == *self {
                row.request_focus();
            }
            if row.clicked() {
                ui.close();
                return true;
            }
        }
        false
    }
}

impl egui::Widget for &mut PictureMode {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let label = ui.label("Picture quality");
        let selected = *self;
        let picker = ComboBox::from_id_salt("picture_quality")
            .width(ui.available_width())
            .selected_text(selected.caption());
        let menu = picker.show_ui(ui, |ui| self.choices(ui));
        let mut response = menu.response.labelled_by(label.id);
        if menu.inner == Some(true) {
            response.request_focus();
        }
        if *self != selected {
            response.mark_changed();
        }
        response
    }
}

impl ConnectionProfile {
    fn endpoint(&self) -> (&str, &str, &str) {
        (self.address.trim(), self.port.trim(), self.username.trim())
    }

    fn default_name(&self) -> String {
        let (address, port, user) = self.endpoint();
        if address.is_empty() {
            return user.into();
        }
        match (port.is_empty(), user.is_empty()) {
            (true, true) => address.into(),
            (true, false) => format!("{address} ({user})"),
            (false, true) => format!("{address}:{port}"),
            (false, false) => format!("{address}:{port} ({user})"),
        }
    }

    fn caption(&self) -> String {
        match self.name.trim() {
            "" => self.default_name(),
            name => name.into(),
        }
    }

    fn normalize(&mut self) {
        for field in [
            &mut self.name,
            &mut self.address,
            &mut self.port,
            &mut self.username,
        ] {
            field.truncate(field.trim_end().len());
            let leading = field.len() - field.trim_start().len();
            field.drain(..leading);
        }
    }

    fn endpoint_fields(&mut self, ui: &mut Ui, editor: &mut Editor) -> bool {
        let port_width = 82.0;
        let spacing = ui.spacing().item_spacing.x;
        let address_width = ui.available_width() - port_width - spacing;
        let address = ui
            .vertical(|ui| {
                ui.set_width(address_width);
                editor.field(ui, Field::Address, &mut self.address)
            })
            .inner;
        let port = ui
            .vertical(|ui| {
                ui.set_width(port_width);
                editor.field(ui, Field::Port, &mut self.port)
            })
            .inner;
        if port.changed() {
            self.port.retain(|c| c.is_ascii_digit());
        }
        let editing = address.has_focus() || port.has_focus();
        !editing && (address.lost_focus() || port.lost_focus())
    }

    fn ui(&mut self, ui: &mut Ui, editor: &mut Editor) -> bool {
        let hint = if self.name.is_empty() {
            self.default_name()
        } else {
            String::new()
        };
        editor.field(ui, Field::Name(&hint), &mut self.name);
        ui.add_space(4.0);
        let endpoint = ui.horizontal(|ui| self.endpoint_fields(ui, editor)).inner;
        ui.add_space(4.0);
        let picture = ui.add(&mut self.picture);
        ui.add_space(4.0);
        let user = editor.field(ui, Field::Username, &mut self.username);
        ui.add_space(4.0);
        let password = editor.field(ui, Field::Password, &mut self.password);
        ui.add_space(4.0);
        let credentials = user.gained_focus() || password.gained_focus();
        credentials || picture.gained_focus() || endpoint
    }
}

pub(crate) struct ConnectForm {
    editor: Editor,
    profiles: Vec<ConnectionProfile>,
    selected: Option<usize>,
    current: ConnectionProfile,
    pub(super) target: Option<Target>,
}

impl Default for ConnectForm {
    fn default() -> Self {
        let profiles = Self::load_profiles().unwrap_or_else(|error| {
            tracing::warn!(%error, "Failed to load address book");
            Vec::new()
        });
        let current = profiles
            .first()
            .cloned()
            .unwrap_or_else(|| ConnectionProfile {
                address: "192.168.0.1".into(),
                port: "5900".into(),
                ..Default::default()
            });
        Self {
            editor: Editor::default(),
            selected: (!profiles.is_empty()).then_some(0),
            profiles,
            current,
            target: None,
        }
    }
}

impl ConnectForm {
    fn load_profiles() -> Result<Vec<ConnectionProfile>, KeyringError> {
        let entry = Entry::new(CREDENTIAL_SERVICE, "address_book");
        let secret = match entry.and_then(|entry| entry.get_password()) {
            Ok(secret) => secret,
            Err(NoEntry | NoDefaultStore) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        serde_json::from_str(&secret)
            .map_err(|error| KeyringError::BadStoreFormat(error.to_string()))
    }

    fn save_profiles(&self) {
        let entry = Entry::new(CREDENTIAL_SERVICE, "address_book");
        let result = entry.and_then(|entry| {
            let secret = serde_json::to_string(&self.profiles)
                .map_err(|error| KeyringError::BadStoreFormat(error.to_string()))?;
            entry.set_password(&secret)
        });
        match result {
            Ok(()) | Err(NoDefaultStore) => {}
            Err(error) => tracing::warn!(%error, "Failed to save address book"),
        }
    }

    fn save_current(&mut self) {
        self.current.normalize();
        if self.selected == Some(0) && self.profiles.first() == Some(&self.current) {
            return;
        }
        if let Some(index) = self.selected.take() {
            self.profiles.remove(index);
        }
        let current = self.current.endpoint();
        self.profiles.retain(|entry| entry.endpoint() != current);
        self.profiles.insert(0, self.current.clone());
        self.selected = Some(0);
        self.save_profiles();
    }

    pub fn show(&mut self, ui: &mut Ui) -> (LogicalSize<u32>, Option<ConnectionRequest>) {
        let frame = egui::Frame::central_panel(ui.style());
        let form = frame.show(ui, |ui| self.ui(ui));
        let size = form.response.rect.size().ceil();
        (LogicalSize::new(size.x as u32, size.y as u32), form.inner)
    }

    fn ui(&mut self, ui: &mut Ui) -> Option<ConnectionRequest> {
        let composing = self.editor.begin(ui);
        let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
        let submit = enter && !Popup::is_any_open(ui.ctx());
        ui.vertical(|ui| {
            ui.set_width(CONNECT_FORM_WIDTH);
            let chosen = self.address_book(ui);
            let preparing = self.current.ui(ui, &mut self.editor);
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
        let (address, port, _) = self.current.endpoint();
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
        let mut selected = self.selected;
        let current = selected.map(|index| self.profiles[index].caption());
        let caption = current.unwrap_or_else(|| "New connection".into());
        let picker = ComboBox::from_id_salt("address_book").width(width);
        let mut chosen = false;
        picker.selected_text(caption).show_ui(ui, |ui| {
            ui.selectable_value(&mut selected, None, "New connection");
            for (index, profile) in self.profiles.iter().enumerate() {
                let caption = profile.caption();
                let choice = ui.selectable_value(&mut selected, Some(index), caption);
                chosen |= choice.clicked();
            }
        });
        if selected == self.selected {
            return chosen;
        }
        self.target = None;
        self.selected = selected;
        match selected {
            Some(index) => self.current.clone_from(&self.profiles[index]),
            None => self.current.name.clear(),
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
            ui.add_enabled(self.selected.is_some(), button)
                .on_hover_text("Delete")
                .clicked()
        });
        if delete.inner
            && let Some(index) = self.selected.take()
        {
            self.target = None;
            self.profiles.remove(index);
            self.current.name.clear();
            self.save_profiles();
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
        let original_name = self
            .selected
            .and_then(|index| self.profiles.get(index))
            .map(|profile| profile.name.trim())
            .unwrap_or_default();
        let rename_pending = self.current.name.trim() != original_name;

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
        self.save_current();
        if rename_pending {
            return None;
        }

        let profile = &self.current;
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
