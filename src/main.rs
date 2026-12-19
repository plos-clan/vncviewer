#![cfg_attr(windows, windows_subsystem = "windows")]

mod client;
mod frame;
mod gui;
mod render;
mod rfb;
mod window;

use client::Stage;
use tracing::Level;

fn main() {
    let level = if cfg!(debug_assertions) {
        Level::TRACE
    } else {
        Level::INFO
    };

    let subscriber = tracing_subscriber::fmt()
        .pretty()
        .with_max_level(level)
        .finish();

    tracing::subscriber::set_global_default(subscriber)
        .expect("failed to setting default subscriber");

    #[cfg(windows)]
    match windows_native_keyring_store::Store::new() {
        Ok(store) => keyring_core::set_default_store(store),
        Err(e) => tracing::warn!("Failed to initialize Windows credential store: {e}"),
    }

    #[cfg(target_os = "linux")]
    match zbus_secret_service_keyring_store::Store::new() {
        Ok(store) => keyring_core::set_default_store(store),
        Err(e) => tracing::warn!("Failed to initialize Secret Service credential store: {e}"),
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let _runtime = rt.enter();

    Stage::run();
}
