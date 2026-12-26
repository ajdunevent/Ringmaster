//! Ringmaster's background service: the ring's link, syncing, notifications and the background
//! status, on the session bus for the window to use. Started by the window, at login, or by
//! D-Bus activation; links no GTK.

use ringmaster_core::service;

fn main() -> std::process::ExitCode {
    ringmaster_core::use_host_system_bus();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ringmaster_core=info,ringmaster_service=info,ringconn=info".into()),
        )
        .init();
    let main = glib::MainLoop::new(None, false);
    let failed = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let (main, failed) = (main.clone(), failed.clone());
        glib::MainContext::default().spawn_local(async move {
            if let Err(e) = service::serve().await {
                tracing::error!(error = format!("{e:#}"), "cannot serve on the session bus");
                failed.set(true);
            }
            main.quit();
        });
    }
    main.run();
    if failed.get() {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}
