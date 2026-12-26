//! The background service on the session bus, and what the window needs to talk to it.
//!
//! The service owns the ring's link, syncing, imports, notifications and the background status;
//! windows come and go without interrupting any of them. Commands and events cross the bus as
//! JSON. Each event carries a sequence number, and `Hello` returns the current state with the
//! number it is current to, so a window that subscribes first and then says hello can drop the
//! events its snapshot already holds.
//!
//! `Hello`, `Quit`, `Replace` and `Goodbye` keep their signatures from build to build, so a window
//! can always replace an older service.

use crate::backend::{self, Command, Event, LinkState};
use crate::status;
use crate::updates::{self, Installed};
use futures::{future, pin_mut, FutureExt, StreamExt};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::message::Header;
use zbus::names::{BusName, OwnedUniqueName, UniqueName};
use zbus::{fdo, interface, object_server::SignalEmitter};

pub const BUS_NAME: &str = "net.dunevent.Ringmaster.Service";
pub const PATH: &str = "/net/dunevent/Ringmaster/Service";
pub const INTERFACE: &str = "net.dunevent.Ringmaster.Service1";
/// Changes with every build of the service and its commands and events, so a window never works
/// with a service from another build.
pub const BUILD: &str = env!("RINGMASTER_BUILD");

/// How long a new service waits for an old one to give up the name.
const NAME_WAIT: Duration = Duration::from_secs(10);
/// How long quitting waits for the link to close cleanly.
const QUIT_WAIT: Duration = Duration::from_secs(5);

/// The version a build string starts with ("0.1.13-…" gives [0, 1, 13]); `None` when it has none.
pub fn version(build: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = build.split('-').next()?.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// Whether a service from `build` is older than this build, and so is replaced by a window from
/// it. A service that reports no version counts as older. One from the same or a newer version is
/// left alone, so a window left over from before an update never stops the newer service.
pub fn older_than_this(build: &str) -> bool {
    match (version(build), version(BUILD)) {
        (None, _) => true,
        (Some(service), Some(window)) => service < window,
        (Some(_), None) => false,
    }
}

pub fn encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("commands and events always serialize")
}

pub fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(bytes)
}

/// The latest event of each kind that describes state, given to a window when it connects.
#[derive(Default)]
pub struct Snapshot {
    pub seq: u64,
    summary: Option<Event>,
    adding: Option<Event>,
    link: Option<Event>,
    telemetry: Option<Event>,
    battery: Option<Event>,
    sync_started: Option<Event>,
    sync_progress: Option<Event>,
    measure_started: Option<Event>,
    measure_progress: Option<Event>,
    importing: Option<Event>,
}

impl Snapshot {
    /// Takes in an event and numbers it.
    pub fn record(&mut self, e: &Event) -> u64 {
        self.seq += 1;
        let keep = Some(e.clone());
        match e {
            Event::Summary(_) => {
                self.summary = keep;
                // The window shows the ring being added until a summary follows.
                self.adding = None;
            }
            Event::Adding(_) => self.adding = keep,
            Event::Link(state) => {
                self.link = keep;
                if !matches!(state, LinkState::Connected { .. }) {
                    self.telemetry = None;
                    self.battery = None;
                    self.sync_started = None;
                    self.sync_progress = None;
                    self.measure_started = None;
                    self.measure_progress = None;
                }
            }
            Event::Telemetry(_) => self.telemetry = keep,
            Event::Battery { .. } => self.battery = keep,
            Event::SyncStarted => {
                self.sync_started = keep;
                self.sync_progress = None;
            }
            Event::SyncProgress { .. } => self.sync_progress = keep,
            Event::SyncFinished { .. } => {
                self.sync_started = None;
                self.sync_progress = None;
            }
            Event::MeasureStarted(_) => {
                self.measure_started = keep;
                self.measure_progress = None;
            }
            Event::MeasureProgress { .. } => self.measure_progress = keep,
            Event::MeasureFinished { .. } => {
                self.measure_started = None;
                self.measure_progress = None;
            }
            Event::ImportStarted => self.importing = keep,
            Event::ImportFinished(_) => self.importing = None,
            _ => {}
        }
        self.seq
    }

    /// In the order a window applies them: the ring, then its link, then what is in progress.
    pub fn events(&self) -> impl Iterator<Item = &Event> {
        [
            &self.summary,
            &self.adding,
            &self.link,
            &self.telemetry,
            &self.battery,
            &self.sync_started,
            &self.sync_progress,
            &self.measure_started,
            &self.measure_progress,
            &self.importing,
        ]
        .into_iter()
        .flatten()
    }

    /// A sync, measurement or import is in progress.
    pub fn busy(&self) -> bool {
        self.sync_started.is_some() || self.measure_started.is_some() || self.importing.is_some()
    }
}

enum Control {
    Quit,
    /// A window from a newer build asked; it starts the next service itself.
    Replace,
    WindowsChanged,
}

#[derive(Default)]
struct Windows(HashSet<OwnedUniqueName>);

struct Service {
    snapshot: Arc<Mutex<Snapshot>>,
    windows: Arc<Mutex<Windows>>,
    commands: async_channel::Sender<Command>,
    control: async_channel::Sender<Control>,
}

#[interface(name = "net.dunevent.Ringmaster.Service1")]
impl Service {
    /// This service's build, the sequence number the snapshot is current to, and the snapshot.
    /// The caller counts as a window until it says goodbye or leaves the bus.
    async fn hello(&self, #[zbus(header)] header: Header<'_>, build: String) -> (String, u64, Vec<Vec<u8>>) {
        if build != BUILD {
            tracing::info!(window = build, service = BUILD, "a window from another build");
        }
        if let Some(sender) = header.sender() {
            let added = self.windows.lock().unwrap_or_else(|p| p.into_inner()).0.insert(sender.to_owned().into());
            if added {
                let _ = self.control.try_send(Control::WindowsChanged);
            }
        }
        let s = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());
        (BUILD.to_string(), s.seq, s.events().map(encode).collect())
    }

    async fn command(&self, payload: Vec<u8>) -> fdo::Result<()> {
        let command: Command = decode(&payload).map_err(|e| fdo::Error::InvalidArgs(format!("not a command: {e}")))?;
        if matches!(command, Command::Shutdown) {
            let _ = self.control.try_send(Control::Quit);
            return Ok(());
        }
        self.commands.send(command).await.map_err(|_| fdo::Error::Failed("the backend has stopped".into()))
    }

    /// Closes the ring's link and exits now.
    async fn quit(&self) {
        let _ = self.control.try_send(Control::Quit);
    }

    /// Exits once no sync, pairing, measurement or import is in progress, without starting
    /// another service. Returns whether something is in progress, so the caller can expect a
    /// wait.
    async fn replace(&self) -> bool {
        let _ = self.control.try_send(Control::Replace);
        self.snapshot.lock().unwrap_or_else(|p| p.into_inner()).busy()
    }

    /// The caller's window has closed.
    async fn goodbye(&self, #[zbus(header)] header: Header<'_>) {
        if let Some(sender) = header.sender() {
            let removed = self.windows.lock().unwrap_or_else(|p| p.into_inner()).0.remove(&OwnedUniqueName::from(sender.to_owned()));
            if removed {
                let _ = self.control.try_send(Control::WindowsChanged);
            }
        }
    }

    #[zbus(signal)]
    async fn event(emitter: &SignalEmitter<'_>, seq: u64, payload: Vec<u8>) -> zbus::Result<()>;
}

/// Asks for the name, waiting for a service being replaced to give it up. `false` when another
/// service keeps it.
async fn own_name(conn: &zbus::Connection) -> zbus::Result<bool> {
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    let deadline = std::time::Instant::now() + NAME_WAIT;
    loop {
        match conn.request_name_with_flags(BUS_NAME, RequestNameFlags::DoNotQueue.into()).await {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => return Ok(true),
            Ok(_) | Err(zbus::Error::NameTaken) if std::time::Instant::now() < deadline => {
                async_io::Timer::after(Duration::from_millis(200)).await;
            }
            Ok(_) | Err(zbus::Error::NameTaken) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
}

/// Removes each window that leaves the bus without saying goodbye, as when it crashes.
fn watch_window(conn: zbus::Connection, name: OwnedUniqueName, windows: Arc<Mutex<Windows>>, control: async_channel::Sender<Control>) {
    glib::spawn_future_local(async move {
        let Ok(dbus) = fdo::DBusProxy::new(&conn).await else { return };
        let Ok(mut changes) = dbus.receive_name_owner_changed_with_args(&[(0, name.as_str())]).await else { return };
        let bus_name = BusName::Unique(UniqueName::from(name.clone()));
        let gone = async {
            if !dbus.name_has_owner(bus_name).await.unwrap_or(false) {
                return;
            }
            while let Some(change) = changes.next().await {
                if change.args().is_ok_and(|a| a.new_owner().is_none()) {
                    return;
                }
            }
        };
        gone.await;
        if windows.lock().unwrap_or_else(|p| p.into_inner()).0.remove(&name) {
            let _ = control.try_send(Control::WindowsChanged);
        }
    });
}

/// Serves Ringmaster on the session bus until asked to quit, replaced, or restarted as a newer
/// version. Returns at once if another service holds the name.
pub async fn serve() -> anyhow::Result<()> {
    let installed = Installed::current();
    let snapshot = Arc::new(Mutex::new(Snapshot::default()));
    let windows = Arc::new(Mutex::new(Windows::default()));
    let (control_tx, control_rx) = async_channel::unbounded();
    // Commands wait here until this service owns the name and its backend runs.
    let (early_tx, early_rx) = async_channel::unbounded::<Command>();
    let service = Service { snapshot: snapshot.clone(), windows: windows.clone(), commands: early_tx, control: control_tx.clone() };
    // Served before the name is taken: a window started through D-Bus activation calls as soon
    // as the name has an owner.
    let conn = zbus::connection::Builder::session()?.serve_at(PATH, service)?.build().await?;
    if !own_name(&conn).await? {
        tracing::info!("another Ringmaster service is running");
        return Ok(());
    }
    let iface = conn.object_server().interface::<_, Service>(PATH).await?;
    tracing::info!(build = BUILD, "service started");

    let (commands, events) = backend::spawn(crate::database_path());
    {
        let commands = commands.clone();
        glib::spawn_future_local(async move {
            while let Ok(c) = early_rx.recv().await {
                if commands.send(c).await.is_err() {
                    return;
                }
            }
        });
    }

    let status = Rc::new(RefCell::new(status::Status::default()));
    let portal = Rc::new(RefCell::new(status::Portal::new()));
    // Times in the status read "yesterday" once the day changes.
    {
        let (status, portal) = (status.clone(), portal.clone());
        glib::timeout_add_seconds_local(60, move || {
            portal.borrow_mut().show(status.borrow().text(chrono::Local::now()));
            glib::ControlFlow::Continue
        });
    }
    let mut notifier = crate::notify::Notifier::new(conn.clone());
    // Held here, so the channel stays open when updates cannot be watched.
    let (updated_tx, updated) = async_channel::bounded(1);
    updates::watch(installed.clone(), updated_tx.clone());
    let mut watched: HashSet<OwnedUniqueName> = HashSet::new();
    let mut update_pending = false;
    // What happens once the backend stops.
    let mut stopping: Option<Stop> = None;

    loop {
        let next = {
            let event = events.recv().fuse();
            let control = control_rx.recv().fuse();
            let update = updated.recv().fuse();
            pin_mut!(event, control, update);
            futures::select! {
                e = event => Next::Event(e.ok()),
                c = control => Next::Control(c.ok()),
                _ = update => Next::Updated,
            }
        };
        match next {
            Next::Event(Some(e)) => {
                if status.borrow_mut().apply(&e) {
                    portal.borrow_mut().show(status.borrow().text(chrono::Local::now()));
                }
                if let Event::Notify(alert) = &e {
                    notifier.show(alert).await;
                    continue;
                }
                // Numbered and sent under the lock, so a snapshot is never older than an event
                // numbered after it.
                let (seq, payload) = {
                    let mut s = snapshot.lock().unwrap_or_else(|p| p.into_inner());
                    (s.record(&e), encode(&e))
                };
                if let Err(e) = Service::event(iface.signal_emitter(), seq, payload).await {
                    tracing::warn!(error = %e, "event not sent");
                }
            }
            // The backend has stopped and closed the link.
            Next::Event(None) => break,
            Next::Control(Some(Control::Quit)) => {
                tracing::info!("quitting");
                stopping = Some(Stop::Quit);
                let _ = commands.send(Command::Shutdown).await;
                let drained = async { while events.recv().await.is_ok() {} };
                let _ = future::select(Box::pin(drained), Box::pin(async_io::Timer::after(QUIT_WAIT))).await;
                break;
            }
            Next::Control(Some(Control::Replace)) => {
                tracing::info!("a window from a newer build is replacing this service");
                stopping = Some(Stop::Replaced);
                let _ = commands.send(Command::StopWhenIdle).await;
            }
            Next::Control(Some(Control::WindowsChanged)) => {
                let current = windows.lock().unwrap_or_else(|p| p.into_inner()).0.clone();
                for name in current.difference(&watched) {
                    watch_window(conn.clone(), name.clone(), windows.clone(), control_tx.clone());
                }
                let closed = !watched.is_empty() && current.is_empty();
                watched = current;
                if closed {
                    let _ = commands.send(Command::WindowVisible(false)).await;
                    if update_pending && stopping.is_none() {
                        tracing::info!("the window closed; restarting as the newer version once nothing is in progress");
                        stopping = Some(Stop::Update);
                        let _ = commands.send(Command::StopWhenIdle).await;
                    }
                }
            }
            // This function holds a sender, so the channel stays open.
            Next::Control(None) => break,
            Next::Updated => {
                update_pending = true;
                if stopping.is_none() && watched.is_empty() {
                    tracing::info!("restarting as the newer version once nothing is in progress");
                    stopping = Some(Stop::Update);
                    let _ = commands.send(Command::StopWhenIdle).await;
                } else if stopping.is_none() {
                    // A window from this build cannot work with a newer service.
                    tracing::info!("restarting as the newer version once the window closes");
                }
            }
        }
    }
    drop(updated_tx);

    if stopping == Some(Stop::Update) {
        // The new service takes the name as soon as it is free.
        let _ = conn.release_name(BUS_NAME).await;
        tracing::info!("starting the newer version");
        if let Err(e) = updates::start_installed(&conn, installed.as_ref()).await {
            tracing::error!(error = format!("{e:#}"), "cannot start the newer version");
        }
    }
    Ok(())
}

enum Next {
    Event(Option<Event>),
    Control(Option<Control>),
    Updated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Quit,
    Replaced,
    Update,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MeasureKind;

    #[test]
    fn versions_compare_in_order() {
        assert_eq!(version("0.1.10-18f3a"), Some(vec![0, 1, 10]));
        assert!(version("0.1.10") > version("0.1.9"));
        assert_eq!(version(""), None);
        assert_eq!(version("abc-1"), None);
        let ours = version(BUILD).unwrap();
        let older = format!("{}.{}.{}-1", ours[0], ours[1], ours[2].wrapping_sub(1));
        if ours[2] > 0 {
            assert!(older_than_this(&older));
        }
        assert!(older_than_this(""));
        assert!(older_than_this("unknown"));
        assert!(!older_than_this(&format!("{}.{}.{}-other", ours[0], ours[1], ours[2])));
        assert!(!older_than_this(&format!("{}.{}.{}-1", ours[0], ours[1], ours[2] + 1)));
        assert!(!older_than_this(&format!("{}.{}.0-1", ours[0], ours[1] + 1)));
    }

    #[test]
    fn snapshot_keeps_what_a_new_window_needs() {
        let mut s = Snapshot::default();
        s.record(&Event::Link(LinkState::Connected { name: "Gen2".into() }));
        s.record(&Event::Battery { percent: Some(70), charging: false });
        s.record(&Event::SyncStarted);
        s.record(&Event::SyncProgress { records: 10, remaining: 5 });
        s.record(&Event::Error("x".into()));
        let seq = s.record(&Event::MeasureStarted(MeasureKind::HeartRate));
        assert_eq!(seq, 6);
        assert!(s.busy());
        let kinds: Vec<String> = s.events().map(|e| format!("{e:?}")).collect();
        assert_eq!(kinds.len(), 5);
        assert!(kinds[0].starts_with("Link"));
        assert!(kinds[2] == "SyncStarted" && kinds[3].starts_with("SyncProgress"));
        s.record(&Event::SyncFinished { error: None });
        s.record(&Event::MeasureFinished { kind: MeasureKind::HeartRate, result: None });
        assert!(!s.busy());
        s.record(&Event::ImportStarted);
        assert!(s.busy());
        s.record(&Event::ImportFinished(Err("no".into())));
        // A lost link ends what depended on it.
        s.record(&Event::SyncStarted);
        s.record(&Event::Link(LinkState::Disconnected));
        assert!(!s.busy());
        assert_eq!(s.events().count(), 1);
        // Through the bus and back.
        let bytes = encode(&Event::Battery { percent: Some(70), charging: true });
        assert!(matches!(decode::<Event>(&bytes).unwrap(), Event::Battery { percent: Some(70), charging: true }));
        let bytes = encode(&Command::ImportOfficial { ring: "AA".into(), path: "/tmp/x.db".into() });
        assert!(matches!(decode::<Command>(&bytes).unwrap(), Command::ImportOfficial { .. }));
    }
}
