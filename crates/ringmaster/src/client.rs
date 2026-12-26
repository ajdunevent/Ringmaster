//! The window's side of the service on the session bus.

use crate::backend::{Command, Event};
use anyhow::{bail, Context, Result};
use futures::{future, StreamExt};
use ringmaster_core::service::{self, BUILD, BUS_NAME, INTERFACE, PATH};
use std::cell::{Cell, RefCell};
use std::time::Duration;

thread_local! {
    static PROXY: RefCell<Option<zbus::Proxy<'static>>> = const { RefCell::new(None) };
    /// The window stopped the service itself, so it is not started again.
    static QUITTING: Cell<bool> = const { Cell::new(false) };
}

/// How long an older service may take to finish a sync, measurement or import
/// before it makes way.
const REPLACE_WAIT_BUSY: Duration = Duration::from_secs(120);
const REPLACE_WAIT: Duration = Duration::from_secs(10);
/// A service that stops again this soon after starting is not restarted more than `RESTARTS`
/// times in a row.
const SHORT_LIFE: Duration = Duration::from_secs(30);
const RESTARTS: u32 = 3;

type Hello = (String, u64, Vec<Vec<u8>>);

fn decode_snapshot(events: &[Vec<u8>]) -> Vec<Event> {
    events
        .iter()
        .filter_map(|b| match service::decode(b) {
            Ok(e) => Some(e),
            Err(e) => {
                tracing::warn!(error = %e, "an event from the service could not be read");
                None
            }
        })
        .collect()
}

async fn hello(proxy: &zbus::Proxy<'static>) -> zbus::Result<Hello> {
    proxy.call("Hello", &(BUILD,)).await
}

fn not_running(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _)
        if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown"
            || name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner")
}

/// Waits for the name to have no owner, or for `limit`.
async fn until_gone(conn: &zbus::Connection, limit: Duration) {
    let Ok(dbus) = zbus::fdo::DBusProxy::new(conn).await else { return };
    let name = zbus::names::BusName::try_from(BUS_NAME).expect("a valid bus name");
    let deadline = std::time::Instant::now() + limit;
    while dbus.name_has_owner(name.clone()).await.unwrap_or(false) && std::time::Instant::now() < deadline {
        glib::timeout_future(Duration::from_millis(100)).await;
    }
}

/// Says hello, starting the service if it is not running: through D-Bus activation where it is
/// installed for that, as in a Flatpak, else from beside this program.
async fn start(proxy: &zbus::Proxy<'static>) -> Result<Hello> {
    match hello(proxy).await {
        Ok(h) => return Ok(h),
        Err(e) if not_running(&e) => {}
        Err(e) => return Err(e).context("the background service did not answer"),
    }
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().context("cannot find this program")?.with_file_name("ringmaster-service");
    std::process::Command::new(&exe)
        // Its own process group, so stopping a window started from a terminal leaves it running.
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot start {}", exe.display()))?;
    for _ in 0..50 {
        glib::timeout_future(Duration::from_millis(100)).await;
        if let Ok(h) = hello(proxy).await {
            return Ok(h);
        }
    }
    bail!("the background service did not start")
}

/// Connects to the service, replacing it first if it is older than this window. Returns the
/// connection, its event stream and owner changes, both subscribed before the snapshot was taken.
async fn connect() -> Result<(zbus::Proxy<'static>, zbus::proxy::SignalStream<'static>, zbus::proxy::OwnerChangedStream<'static>, u64, Vec<Event>)>
{
    let conn = zbus::Connection::session().await.context("no session bus")?;
    let proxy: zbus::Proxy<'static> = zbus::Proxy::new(&conn, BUS_NAME, PATH, INTERFACE).await?;
    // Subscribed before saying hello, so nothing between the snapshot and the stream is lost.
    let signals = proxy.receive_signal("Event").await?;
    let owners = proxy.receive_owner_changed().await?;
    let (mut build, mut seq, mut snapshot) = start(&proxy).await?;
    if service::older_than_this(&build) {
        tracing::info!(service = build, window = BUILD, "replacing an older background service");
        let busy: bool = proxy.call("Replace", &()).await.unwrap_or(false);
        until_gone(&conn, if busy { REPLACE_WAIT_BUSY } else { REPLACE_WAIT }).await;
        (build, seq, snapshot) = start(&proxy).await?;
        if service::older_than_this(&build) {
            bail!("the background service is from an older Ringmaster ({build}); quit Ringmaster and open it again");
        }
    } else if build != BUILD {
        // A window left over from before an update leaves the newer service running.
        tracing::info!(service = build, window = BUILD, "leaving a background service of the same or a newer version");
    }
    Ok((proxy, signals, owners, seq, decode_snapshot(&snapshot)))
}

/// Carries `commands` to the service and its events to `events` for as long as the window lives,
/// starting the service again if it stops without being asked to.
pub async fn run(commands: async_channel::Receiver<Command>, events: async_channel::Sender<Event>) {
    let (proxy, mut signals, mut owners, mut seq, snapshot) = match connect().await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "cannot reach the background service");
            let _ = events.send(Event::Error(format!("{e:#}"))).await;
            return;
        }
    };
    for e in snapshot {
        let _ = events.send(e).await;
    }
    PROXY.with(|p| *p.borrow_mut() = Some(proxy.clone()));
    {
        let proxy = proxy.clone();
        glib::spawn_future_local(async move {
            while let Ok(c) = commands.recv().await {
                let r: zbus::Result<()> = proxy.call("Command", &(service::encode(&c),)).await;
                if let Err(e) = r {
                    tracing::warn!(error = %e, "command not delivered");
                }
            }
        });
    }
    let mut started = std::time::Instant::now();
    let mut quick_restarts = 0;
    loop {
        match future::select(signals.next(), owners.next()).await {
            future::Either::Left((Some(msg), _)) => {
                let Ok((n, payload)) = msg.body().deserialize::<(u64, Vec<u8>)>() else { continue };
                if n <= seq {
                    continue;
                }
                seq = n;
                match service::decode::<Event>(&payload) {
                    Ok(e) => {
                        if events.send(e).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "an event from the service could not be read"),
                }
            }
            // A new service, after a crash or a quit from elsewhere: start over from its snapshot.
            future::Either::Right((Some(Some(_)), _)) => match hello(&proxy).await {
                Ok((_, n, snapshot)) => {
                    started = std::time::Instant::now();
                    seq = n;
                    for e in decode_snapshot(&snapshot) {
                        let _ = events.send(e).await;
                    }
                }
                Err(e) => tracing::warn!(error = %e, "the new background service did not answer"),
            },
            future::Either::Right((Some(None), _)) => {
                seq = 0;
                if QUITTING.with(|q| q.get()) {
                    continue;
                }
                quick_restarts = if started.elapsed() < SHORT_LIFE { quick_restarts + 1 } else { 0 };
                if quick_restarts > RESTARTS {
                    let _ = events.send(Event::Error("the background service keeps stopping; see its log".into())).await;
                    continue;
                }
                tracing::warn!("the background service stopped; starting it again");
                glib::timeout_future(Duration::from_secs(1)).await;
                if let Err(e) = start(&proxy).await {
                    let _ = events.send(Event::Error(format!("{e:#}"))).await;
                }
            }
            _ => return,
        }
    }
}

/// Stops the service, waiting for it to take the request; it is not started again.
pub async fn quit_service() {
    QUITTING.with(|q| q.set(true));
    if let Some(proxy) = PROXY.with(|p| p.borrow().clone()) {
        let r: zbus::Result<()> = proxy.call("Quit", &()).await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "the background service did not take the request to quit");
        }
    }
}

/// Tells the service the window has closed, so it can stop connections kept for the window and
/// restart as a newer version if one is waiting.
pub async fn goodbye() {
    if let Some(proxy) = PROXY.with(|p| p.borrow().clone()) {
        let r: zbus::Result<()> = proxy.call("Goodbye", &()).await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "the background service did not hear the window close");
        }
    }
}

/// A process from Ringmaster 0.1.12 or earlier, which ran the link itself in one process that
/// switched between a window and `--hidden`, would hold the app's name and keep the ring. Asks
/// it to quit before this window registers. Runs before GTK starts.
pub fn retire_single_process() {
    let result = async_io::block_on(async {
        let conn = zbus::Connection::session().await?;
        let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
        let owned = |name: &'static str| {
            let dbus = dbus.clone();
            async move { dbus.name_has_owner(zbus::names::BusName::try_from(name).expect("a valid bus name")).await.unwrap_or(false) }
        };
        if !owned(ringmaster_core::APP_ID).await || owned(BUS_NAME).await {
            return Ok::<_, zbus::Error>(());
        }
        let actions = || async {
            let reply = conn.call_method(Some(ringmaster_core::APP_ID), APP_PATH, Some("org.gtk.Actions"), "List", &()).await?;
            reply.body().deserialize::<Vec<String>>()
        };
        let mut list = actions().await.unwrap_or_default();
        if list.iter().any(|a| a == WINDOW_MARK) {
            return Ok(());
        }
        if !list.iter().any(|a| a == "quit") {
            // The `--hidden` process of those versions has no actions; activating it makes it
            // close the link and become a window, which has a quit action.
            tracing::info!("asking a background process from an earlier version to quit");
            let platform: std::collections::HashMap<&str, zbus::zvariant::Value> = Default::default();
            conn.call_method(Some(ringmaster_core::APP_ID), APP_PATH, Some("org.gtk.Application"), "Activate", &(platform,)).await?;
            for _ in 0..100 {
                async_io::Timer::after(Duration::from_millis(100)).await;
                list = actions().await.unwrap_or_default();
                if list.iter().any(|a| a == "quit" || a == WINDOW_MARK) {
                    break;
                }
            }
            if !list.iter().any(|a| a == "quit") || list.iter().any(|a| a == WINDOW_MARK) {
                return Ok(());
            }
        } else {
            tracing::info!("asking a window from an earlier version to quit");
        }
        let params: Vec<zbus::zvariant::Value> = Vec::new();
        let platform: std::collections::HashMap<&str, zbus::zvariant::Value> = Default::default();
        conn.call_method(Some(ringmaster_core::APP_ID), APP_PATH, Some("org.gtk.Actions"), "Activate", &("quit", params, platform)).await?;
        for _ in 0..50 {
            if !owned(ringmaster_core::APP_ID).await {
                break;
            }
            async_io::Timer::after(Duration::from_millis(100)).await;
        }
        Ok(())
    });
    if let Err(e) = result {
        tracing::warn!(error = %e, "cannot check for a Ringmaster process from an earlier version");
    }
}

/// Where GApplication exports the app's actions.
const APP_PATH: &str = "/net/dunevent/Ringmaster";
/// An action only windows that use the service have, so a newer window never takes one for a
/// process from an earlier version.
pub const WINDOW_MARK: &str = "uses-service";
