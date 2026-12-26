mod autostart;
mod client;
mod ui;

pub use ringmaster_core::{backend, database_path, import, settings, sleep, stages, store};

use adw::prelude::*;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

const APP_ID: &str = ringmaster_core::APP_ID;

const USAGE: &str = "\
Usage: ringmaster [--hidden | --import-probe-report FILE | --import-ringconn-app FILE]

  --hidden                    start the background service without a window, as at login
  --import-probe-report FILE  copy the history pages in a ringprobe report into the database
  --import-ringconn-app FILE  copy all history from the official app's ring_conn.db into the
                              database, for the most recently synced ring";

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Login entries written by Ringmaster 0.1.12 and earlier run `ringmaster --hidden`. The
    // service takes this process over before anything else loads.
    if let [flag] = args.as_slice() {
        if flag == "--hidden" {
            return run_service();
        }
    }
    ringmaster_core::use_host_system_bus();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "ringmaster=info,ringmaster_core=info".into()))
        .init();
    match args.as_slice() {
        [] => {}
        [flag, file] if flag == "--import-probe-report" => return import(file),
        [flag, file] if flag == "--import-ringconn-app" => return import_official(file),
        _ => {
            eprintln!("{USAGE}");
            return glib::ExitCode::FAILURE;
        }
    };

    client::retire_single_process();
    let app = adw::Application::builder().application_id(APP_ID).build();
    let window: Rc<RefCell<Option<ui::Window>>> = Default::default();
    app.connect_activate(move |app| {
        if let Some(existing) = window.borrow().as_ref() {
            existing.window.present();
            return;
        }
        let store = match store::Store::open(&database_path()) {
            Ok(s) => Some(Rc::new(s)),
            Err(e) => {
                tracing::error!(error = %e, "cannot open the database for reading");
                None
            }
        };
        if let Some(store) = &store {
            autostart::update_entry(store.clone());
        }
        // The window opens at once; the service's state arrives once it answers.
        let (commands, to_service) = async_channel::unbounded();
        let (from_service, events) = async_channel::unbounded();
        glib::spawn_future_local(client::run(to_service, from_service));
        let built = ui::build_window(app, commands, store);
        built.window.present();
        window.replace(Some(built));
        let window = window.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                if let Some(w) = window.borrow().as_ref() {
                    w.apply(event);
                }
            }
        });
    });
    // GTK would otherwise parse leftover arguments as files to open.
    app.run_with_args(&[] as &[&str])
}

/// Replaces this process with the background service installed beside it.
fn run_service() -> glib::ExitCode {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map(|e| e.with_file_name("ringmaster-service")).unwrap_or_else(|_| PathBuf::from("ringmaster-service"));
    let error = std::process::Command::new(&exe).exec();
    eprintln!("cannot start {}: {error}", exe.display());
    glib::ExitCode::FAILURE
}

/// Has a running service resend the summary after an import from the command line; starts none.
fn refresh_service() {
    let result = async_io::block_on(async {
        let conn = zbus::Connection::session().await?;
        let payload = ringmaster_core::service::encode(&backend::Command::Refresh);
        let message = zbus::message::Message::method_call(ringmaster_core::service::PATH, "Command")?
            .destination(ringmaster_core::service::BUS_NAME)?
            .interface(ringmaster_core::service::INTERFACE)?
            .with_flags(zbus::message::Flags::NoAutoStart)?
            .build(&(payload,))?;
        zbus::Connection::send(&conn, &message).await?;
        // A round trip after it, so the command has left before this process exits.
        zbus::fdo::DBusProxy::new(&conn).await?.get_id().await?;
        Ok::<_, zbus::Error>(())
    });
    if let Err(e) = result {
        tracing::debug!(error = %e, "no background service to refresh");
    }
}

fn import_official(file: &str) -> glib::ExitCode {
    let path = database_path();
    let result = store::Store::open(&path).and_then(|mut s| {
        let ring = s.default_ring()?.ok_or_else(|| anyhow::anyhow!("connect a ring in Ringmaster first; its history goes to that ring"))?;
        import::official_app(&mut s, &ring, std::path::Path::new(file)).map(|summary| (ring, summary))
    });
    match result {
        Ok((ring, s)) => {
            println!(
                "Imported {} readings for {ring} ({} new), {} step counts and {} records of the app's own results",
                s.epochs, s.new_epochs, s.steps, s.records
            );
            refresh_service();
            glib::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("import failed: {e:#}");
            glib::ExitCode::FAILURE
        }
    }
}

fn import(file: &str) -> glib::ExitCode {
    let path = database_path();
    let result = store::Store::open(&path).and_then(|mut s| import::probe_report(&mut s, std::path::Path::new(file)));
    match result {
        Ok(s) => {
            println!(
                "Imported {} pages for {} into {} ({} new rows, {} damaged pages skipped)",
                s.pages,
                s.ring,
                path.display(),
                s.new_rows,
                s.skipped
            );
            refresh_service();
            glib::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("import failed: {e:#}");
            glib::ExitCode::FAILURE
        }
    }
}
