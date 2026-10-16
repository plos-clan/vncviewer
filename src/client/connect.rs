use std::num::NonZeroU16;

use egui::{TextEdit, Ui};
use keyring_core::{Entry, Error as KeyringError};
use serde::{Deserialize, Serialize};
use vnc::Credentials;

use super::connection::ConnectionRequest;

const CONNECT_FORM_WIDTH: f32 = 300.0;
const CREDENTIAL_SERVICE: &str = "vncviewer.connect_form";

#[derive(Clone, Default, Deserialize, Serialize)]
struct ConnectionProfile {
    name: String,
    address: String,
    port: String,
    username: String,
    password: String,
}

impl ConnectionProfile {
    fn default_name(&self) -> String {
        let address = self.address.trim();
        let port = self.port.trim();
        let username = self.username.trim();
        let host = match (address.is_empty(), port.is_empty()) {
            (true, _) => String::new(),
            (_, true) => address.to_owned(),
            _ => format!("{address}:{port}"),
        };

        match (host.is_empty(), username.is_empty()) {
            (true, true) => String::new(),
            (true, false) => username.to_owned(),
            (false, true) => host,
            (false, false) => format!("{host} ({username})"),
        }
    }

    fn ui(&mut self, ui: &mut Ui) {
        let field_width = ui.available_width();
        let height = ui.spacing().interact_size.y;
        let field = |ui: &mut Ui, label, edit| {
            ui.label(label);
            ui.add_sized([field_width, height], edit);
            ui.add_space(4.0);
        };

        let name_hint = self.default_name();
        field(
            ui,
            "Name",
            TextEdit::singleline(&mut self.name).hint_text(name_hint),
        );

        let port_width = 82.0;
        let spacing = ui.spacing().item_spacing.x;
        let address_width = field_width - port_width - spacing;

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(address_width);
                ui.label("Address");
                ui.add_sized(
                    [address_width, height],
                    TextEdit::singleline(&mut self.address),
                );
            });
            ui.vertical(|ui| {
                ui.set_width(port_width);
                ui.label("Port");
                ui.add_sized(
                    [port_width, height],
                    TextEdit::singleline(&mut self.port).hint_text("Port"),
                );
            });
            self.port.retain(|c| c.is_ascii_digit());
        });
        ui.add_space(4.0);

        field(ui, "Username", TextEdit::singleline(&mut self.username));
        field(
            ui,
            "Password",
            TextEdit::singleline(&mut self.password).password(true),
        );
        ui.add_space(4.0);
    }
}

pub(crate) struct ConnectForm {
    profiles: Vec<ConnectionProfile>,
    selected: Option<usize>,
    current: ConnectionProfile,
}

impl Default for ConnectForm {
    fn default() -> Self {
        let profiles = match Entry::new(CREDENTIAL_SERVICE, "address_book")
            .and_then(|entry| entry.get_password())
        {
            Ok(secret) => serde_json::from_str(&secret).unwrap_or_else(|e| {
                tracing::warn!("Failed to load address book: {e}");
                Vec::new()
            }),
            Err(KeyringError::NoEntry | KeyringError::NoDefaultStore) => Vec::new(),
            Err(e) => {
                tracing::warn!("Failed to load address book: {e}");
                Vec::new()
            }
        };

        let selected = (!profiles.is_empty()).then_some(0);
        let current = profiles.first().cloned().unwrap_or(ConnectionProfile {
            address: "192.168.0.1".to_owned(),
            port: "5900".to_owned(),
            ..Default::default()
        });

        Self {
            profiles,
            selected,
            current,
        }
    }
}

impl ConnectForm {
    fn save_profiles(&self) {
        let secret = match serde_json::to_string(&self.profiles) {
            Ok(secret) => secret,
            Err(e) => {
                tracing::warn!("Failed to save address book: {e}");
                return;
            }
        };

        match Entry::new(CREDENTIAL_SERVICE, "address_book")
            .and_then(|entry| entry.set_password(&secret))
        {
            Ok(()) | Err(KeyringError::NoDefaultStore) => {}
            Err(e) => tracing::warn!("Failed to save address book: {e}"),
        }
    }

    fn save_current(&mut self) {
        let profile = ConnectionProfile {
            name: self.current.name.trim().to_owned(),
            address: self.current.address.trim().to_owned(),
            port: self.current.port.trim().to_owned(),
            username: self.current.username.trim().to_owned(),
            password: self.current.password.clone(),
        };

        if let Some(index) = self
            .selected
            .take()
            .filter(|&index| index < self.profiles.len())
        {
            self.profiles.remove(index);
        }

        self.profiles.retain(|entry| {
            entry.address != profile.address
                || entry.port != profile.port
                || entry.username != profile.username
        });
        self.profiles.insert(0, profile.clone());
        self.current = profile;
        self.selected = Some(0);
        self.save_profiles();
    }

    pub(crate) fn ui(&mut self, ui: &mut Ui) -> Option<ConnectionRequest> {
        ui.vertical(|ui| {
            ui.set_width(CONNECT_FORM_WIDTH);
            self.address_book(ui);
            self.current.ui(ui);
            self.submit_button(ui)
        })
        .inner
    }

    fn pick_profile(&self, ui: &mut Ui, width: f32) -> Option<Option<usize>> {
        let profile_name = |profile: &ConnectionProfile| {
            let name = profile.name.trim();
            if name.is_empty() {
                profile.default_name()
            } else {
                name.to_owned()
            }
        };

        let mut selected = self.selected;
        let selected_text = selected
            .and_then(|index| self.profiles.get(index))
            .map(profile_name)
            .unwrap_or_else(|| "New connection".to_owned());

        egui::ComboBox::from_id_salt("address_book")
            .selected_text(selected_text)
            .width(width)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut selected, None, "New connection");
                for (index, profile) in self.profiles.iter().enumerate() {
                    let name = profile_name(profile);
                    ui.selectable_value(&mut selected, Some(index), name);
                }
            });

        (selected != self.selected).then_some(selected)
    }

    fn address_book(&mut self, ui: &mut Ui) {
        ui.label("Address Book");
        let delete_width = ui.spacing().interact_size.y;
        let (picked, delete) = ui
            .horizontal(|ui| {
                let spacing = ui.spacing().item_spacing.x;
                let width = ui.available_width() - delete_width - spacing;
                let picked = self.pick_profile(ui, width);
                let delete_size = egui::Vec2::splat(delete_width);
                let button = egui::Button::new("\u{00d7}").min_size(delete_size);
                let delete = ui
                    .add_enabled(self.selected.is_some(), button)
                    .on_hover_text("Delete");

                (picked, delete.clicked())
            })
            .inner;

        if let Some(picked) = picked {
            self.selected = picked.filter(|&index| index < self.profiles.len());
            let profile = self.selected.and_then(|index| self.profiles.get(index));
            if let Some(profile) = profile {
                self.current = profile.clone();
            } else {
                self.current.name.clear();
            }
        }

        if delete
            && let Some(index) = self
                .selected
                .take()
                .filter(|&index| index < self.profiles.len())
        {
            self.profiles.remove(index);
            self.current.name.clear();
            self.save_profiles();
        }

        ui.add_space(4.0);
    }

    fn submit_button(&mut self, ui: &mut Ui) -> Option<ConnectionRequest> {
        let has_address = !self.current.address.trim().is_empty();
        let port = self.current.port.trim().parse::<NonZeroU16>().ok();
        let can_connect = has_address && port.is_some();
        let enter_pressed = ui.input(|input| input.key_pressed(egui::Key::Enter));
        let height = ui.spacing().interact_size.y + 4.0;
        let original_name = self
            .selected
            .and_then(|index| self.profiles.get(index))
            .map(|profile| profile.name.trim())
            .unwrap_or_default();
        let rename_pending = self.current.name.trim() != original_name;

        let label = if rename_pending { "Save" } else { "Connect" };
        let button_response = ui.add_enabled_ui(can_connect, |ui| {
            ui.add_sized([ui.available_width(), height], egui::Button::new(label))
        });

        let clicked = button_response.inner.clicked();
        if !can_connect || !(clicked || enter_pressed) {
            return None;
        }

        let port = port?;
        self.save_current();
        if rename_pending {
            return None;
        }

        let has_username = !self.current.username.is_empty();
        let has_password = !self.current.password.is_empty();
        let username = has_username.then(|| self.current.username.clone());
        let password = has_password.then(|| self.current.password.clone());

        Some(ConnectionRequest {
            address: self.current.address.clone(),
            port,
            credentials: Credentials::new(username, password),
        })
    }
}
