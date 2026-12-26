//! Start at login. A Flatpak cannot write its own autostart entry and asks through the Background
//! portal; outside Flatpak the entry is written directly. The entry starts the background service.

use crate::store::Store;
use anyhow::{Context, Result};
use ringmaster_core::in_flatpak;
use std::path::PathBuf;
use std::rc::Rc;

const DESKTOP_ID: &str = "net.dunevent.Ringmaster.desktop";
/// Settings key holding the command the login entry was last written with.
const ENTRY_KEY: &str = "autostart_command";
const COMMAND: &str = "ringmaster-service";

fn entry_path() -> PathBuf {
    glib::user_config_dir().join("autostart").join(DESKTOP_ID)
}

pub async fn set(enabled: bool) -> Result<()> {
    if in_flatpak() {
        let response = ashpd::desktop::background::Background::request()
            .reason("Start Ringmaster's background service at login to keep the ring synced")
            .auto_start(enabled)
            .command([COMMAND])
            .dbus_activatable(false)
            .send()
            .await
            .context("the Background portal is unavailable")?
            .response()
            .context("start at login was refused")?;
        if enabled && !response.auto_start() {
            anyhow::bail!("start at login was refused");
        }
        return Ok(());
    }
    let path = entry_path();
    if !enabled {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("cannot remove the autostart entry"),
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe().context("cannot find the Ringmaster executable")?.with_file_name(COMMAND);
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Ringmaster\nExec=\"{}\"\nIcon=net.dunevent.Ringmaster\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n",
        exe.display()
    );
    std::fs::create_dir_all(path.parent().expect("autostart path has a parent")).context("cannot create the autostart folder")?;
    std::fs::write(&path, entry).context("cannot write the autostart entry")
}

/// Rewrites the login entry once for the service, when Start at login was turned on before the
/// service existed and the entry still runs `ringmaster --hidden`. That command keeps working,
/// since it hands over to the service, so a failure here changes nothing.
pub fn update_entry(store: Rc<Store>) {
    let enabled = store.settings().map(|s| s.start_at_login).unwrap_or(false);
    if !enabled || store.value(ENTRY_KEY).ok().flatten().as_deref() == Some(COMMAND) {
        return;
    }
    glib::spawn_future_local(async move {
        match set(true).await {
            Ok(()) => {
                if let Err(e) = store.set_value(ENTRY_KEY, COMMAND) {
                    tracing::warn!(error = %e, "cannot note the updated login entry");
                }
                tracing::info!("the login entry now starts the background service");
            }
            Err(e) => tracing::info!(error = format!("{e:#}"), "the login entry was left as it was"),
        }
    });
}

/// Notes that the login entry runs the service, after Preferences writes it.
pub fn written(store: &Store) {
    let _ = store.set_value(ENTRY_KEY, COMMAND);
}
