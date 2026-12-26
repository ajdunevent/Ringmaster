//! Ringmaster without its window: the ring's link, syncing, storage, notifications and the
//! background service that owns them. Nothing here links GTK.

pub mod backend;
pub mod import;
mod notify;
pub mod service;
pub mod settings;
pub mod sleep;
pub mod stages;
pub mod status;
pub mod store;
mod updates;

use std::path::PathBuf;

pub const APP_ID: &str = "net.dunevent.Ringmaster";

pub fn database_path() -> PathBuf {
    glib::user_data_dir().join("ringmaster").join("ringmaster.db")
}

pub fn in_flatpak() -> bool {
    std::path::Path::new("/.flatpak-info").exists()
}

/// Distrobox leaves the host's system bus, where BlueZ lives, out of the container; it stays
/// reachable under `/run/host`. Has to run before any other thread starts.
pub fn use_host_system_bus() {
    const CONTAINER: &str = "/run/dbus/system_bus_socket";
    const HOST: &str = "/run/host/run/dbus/system_bus_socket";
    if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none()
        && !std::path::Path::new(CONTAINER).exists()
        && std::path::Path::new(HOST).exists()
    {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={HOST}"));
    }
}
