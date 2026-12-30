use std::borrow::Cow;

use keyring_core::Error::{NoDefaultStore, NoEntry};
use keyring_core::{Entry, Error as KeyringError};
use serde::{Deserialize, Serialize};

use crate::rfb::PictureMode;

const SERVICE: &str = "vncviewer.connect_form";
const ACCOUNT: &str = "address_book";

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Profile {
    pub(super) name: String,
    pub(super) address: String,
    pub(super) port: String,
    pub(super) username: String,
    pub(super) password: String,
    #[serde(default)]
    pub(super) picture: PictureMode,
}

impl Profile {
    pub(super) fn endpoint(&self) -> (&str, &str, &str) {
        (self.address.trim(), self.port.trim(), self.username.trim())
    }

    pub(super) fn default_name(&self) -> String {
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

    pub(super) fn caption(&self) -> Cow<'_, str> {
        match self.name.trim() {
            "" => self.default_name().into(),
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
}

pub(super) struct AddressBook {
    profiles: Vec<Profile>,
    selected: Option<usize>,
    pub(super) current: Profile,
}

impl Default for AddressBook {
    fn default() -> Self {
        let profiles = Self::load().unwrap_or_else(|error| {
            tracing::warn!(%error, "Failed to load address book");
            Vec::new()
        });
        let current = profiles.first().cloned().unwrap_or_else(|| Profile {
            address: "192.168.0.1".into(),
            port: "5900".into(),
            ..Default::default()
        });
        Self {
            selected: (!profiles.is_empty()).then_some(0),
            profiles,
            current,
        }
    }
}

impl AddressBook {
    fn load() -> Result<Vec<Profile>, KeyringError> {
        let entry = Entry::new(SERVICE, ACCOUNT);
        let secret = match entry.and_then(|entry| entry.get_password()) {
            Ok(secret) => secret,
            Err(NoEntry | NoDefaultStore) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        serde_json::from_str(&secret)
            .map_err(|error| KeyringError::BadStoreFormat(error.to_string()))
    }

    pub(super) fn persist(&self) {
        let entry = Entry::new(SERVICE, ACCOUNT);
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

    pub(super) fn remember(&mut self) -> bool {
        self.current.normalize();
        if self.selected == Some(0) && self.profiles.first() == Some(&self.current) {
            return false;
        }
        if let Some(index) = self.selected.take() {
            self.profiles.remove(index);
        }
        let current = self.current.endpoint();
        self.profiles.retain(|entry| entry.endpoint() != current);
        self.profiles.insert(0, self.current.clone());
        self.selected = Some(0);
        true
    }

    pub(super) fn selection(&self) -> Option<(usize, &Profile)> {
        let index = self.selected?;
        Some((index, &self.profiles[index]))
    }

    pub(super) fn captions(&self) -> impl Iterator<Item = Cow<'_, str>> {
        self.profiles.iter().map(Profile::caption)
    }

    pub(super) fn select(&mut self, index: Option<usize>) -> bool {
        if index == self.selected {
            return false;
        }
        if let Some(i) = index {
            let Some(entry) = self.profiles.get(i) else {
                return false;
            };
            self.current.clone_from(entry);
        } else {
            self.current.name.clear();
        }
        self.selected = index;
        true
    }

    pub(super) fn delete(&mut self) {
        if let Some(index) = self.selected.take() {
            self.profiles.remove(index);
            self.current.name.clear();
        }
    }

    pub(super) fn renamed(&self) -> bool {
        let original = self
            .selection()
            .map(|(_, entry)| entry.name.trim())
            .unwrap_or_default();
        self.current.name.trim() != original
    }
}
