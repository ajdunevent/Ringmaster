//! Noticing that a newer Ringmaster has been installed while the service runs, and starting it.
//!
//! In a Flatpak an update leaves the running instance on the old version. Flatpak creates
//! `/app/.updated` in the running version once a newer one is installed, so that file is watched,
//! and the Flatpak portal's `Spawn` starts the newest version. (`/app/.removed`, which marks an
//! uninstall, is not watched.) The portal's own update monitor is not used: it checks the network
//! every 30 minutes, reacts late, and is skipped on metered connections. Outside Flatpak the
//! service's own executable is replaced on disk, so that file is watched and the new one is
//! started over this process.

use gio::prelude::*;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zbus::zvariant::{OwnedFd, Value};

const FLATPAK: &str = "org.freedesktop.portal.Flatpak";
const FLATPAK_PATH: &str = "/org/freedesktop/portal/Flatpak";
/// `FLATPAK_SPAWN_FLAGS_LATEST_VERSION`.
const SPAWN_LATEST_VERSION: u32 = 2;
/// Created by Flatpak in the running version's `/app` once a newer version is installed.
const FLATPAK_UPDATED: &str = "/app/.updated";
/// Time for Flatpak, or a package manager, to finish installing the update.
const SETTLE: Duration = Duration::from_secs(5);

/// The executable this process started from, as it was then.
#[derive(Clone)]
pub struct Installed {
    path: PathBuf,
    identity: Option<(u64, u64, i64)>,
}

impl Installed {
    pub fn current() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        // A replaced executable reads as "… (deleted)"; the path it was started as stays.
        let path = PathBuf::from(path.to_string_lossy().trim_end_matches(" (deleted)"));
        let identity = identity(&path);
        Some(Self { path, identity })
    }

    fn replaced(&self) -> bool {
        let now = identity(&self.path);
        now.is_some() && now != self.identity
    }
}

fn identity(path: &Path) -> Option<(u64, u64, i64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.ino(), m.len(), m.mtime()))
}

/// Sends on `tx` once a newer version is installed; never, when that cannot be watched.
pub fn watch(installed: Option<Installed>, tx: async_channel::Sender<()>) {
    if crate::in_flatpak() {
        watch_path(Path::new(FLATPAK_UPDATED), SETTLE, tx, || Path::new(FLATPAK_UPDATED).exists());
    } else if let Some(installed) = installed {
        let path = installed.path.clone();
        watch_path(&path, SETTLE, tx, move || installed.replaced());
    }
}

/// Watches `path` and sends on `tx` once `updated` holds, `settle` after the event that showed it.
/// Any event leads to the check, since a monitor reports other changes too.
fn watch_path(path: &Path, settle: Duration, tx: async_channel::Sender<()>, updated: impl Fn() -> bool + 'static) {
    let file = gio::File::for_path(path);
    // Started before the first check, so an update that lands in between is not missed.
    let monitor = match file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
        Ok(m) => m,
        Err(e) => {
            tracing::info!(error = %e, path = %path.display(), "updates cannot be watched");
            return;
        }
    };
    let updated = std::rc::Rc::new(updated);
    let pending = std::rc::Rc::new(std::cell::Cell::new(false));
    let check = {
        let path = path.to_owned();
        move || {
            if !updated() || pending.replace(true) {
                return;
            }
            let (updated, tx, pending, path) = (updated.clone(), tx.clone(), pending.clone(), path.clone());
            glib::timeout_add_local_once(settle, move || {
                pending.set(false);
                if updated() {
                    tracing::info!(path = %path.display(), "a newer version is installed");
                    let _ = tx.try_send(());
                }
            });
        }
    };
    check();
    monitor.connect_changed(move |_, _, _, _| check());
    // The monitor stops when dropped, and this process watches until it ends.
    std::mem::forget(monitor);
}

/// Starts the newest installed service. In a Flatpak it is a new instance of the app; elsewhere
/// it replaces this process, so this returns only on failure.
pub async fn start_installed(conn: &zbus::Connection, installed: Option<&Installed>) -> anyhow::Result<()> {
    if crate::in_flatpak() {
        let bytes = |s: &str| {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        };
        let fds: HashMap<u32, OwnedFd> = HashMap::new();
        let env: HashMap<String, String> = HashMap::new();
        let options: HashMap<&str, Value> = HashMap::new();
        conn.call_method(
            Some(FLATPAK),
            FLATPAK_PATH,
            Some(FLATPAK),
            "Spawn",
            &(bytes("/"), vec![bytes("ringmaster-service")], fds, env, SPAWN_LATEST_VERSION, options),
        )
        .await?;
        return Ok(());
    }
    use std::os::unix::process::CommandExt;
    let installed = installed.ok_or_else(|| anyhow::anyhow!("the executable is unknown"))?;
    let error = std::process::Command::new(&installed.path).exec();
    Err(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the main context until `rx` receives or `limit` passes; whether it received.
    fn received_within(rx: &async_channel::Receiver<()>, limit: Duration) -> bool {
        let ctx = glib::MainContext::default();
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            ctx.iteration(false);
            if rx.try_recv().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn a_marker_file_is_noticed_once_it_exists() {
        let ctx = glib::MainContext::default();
        let _guard = ctx.acquire().expect("the test owns the main context");
        let dir = std::env::temp_dir().join(format!("ringmaster-updates-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(".updated");
        let _ = std::fs::remove_file(&marker);
        let (tx, rx) = async_channel::bounded(1);
        let check = marker.clone();
        watch_path(&marker, Duration::from_millis(200), tx, move || check.exists());
        // Other files changing beside it are not an update.
        std::fs::write(dir.join(".removed"), b"").unwrap();
        assert!(!received_within(&rx, Duration::from_millis(600)));
        std::fs::write(&marker, b"").unwrap();
        assert!(received_within(&rx, Duration::from_secs(3)));

        // A marker that is already there when the watch starts counts too.
        let (tx, rx) = async_channel::bounded(1);
        let check = marker.clone();
        watch_path(&marker, Duration::from_millis(200), tx, move || check.exists());
        assert!(received_within(&rx, Duration::from_secs(3)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
