//! CorrosionShell desktop app (GTK4 + libadwaita).
//!
//! Threading model: GTK owns the main thread. All network I/O runs on a
//! shared multi-threaded tokio runtime ([`runtime()`]); results come back to
//! the UI over `async-channel`s that are awaited with
//! `glib::spawn_future_local`, so widgets are only touched on the main thread.

mod connection_dialog;
mod editor;
mod file_panel;
mod files_tab;
mod keyring;
mod local_panel;
mod login;
mod nettools_tab;
mod panes;
mod prompts;
mod rdp_tab;
mod remote;
mod sidebar;
mod terminal;
mod transfer_queue;
mod transfer_tab;
mod tunnels;
mod window;

use std::sync::OnceLock;

use adw::prelude::*;
use tracing_subscriber::EnvFilter;

pub const APP_ID: &str = "io.github.acidz67.CorrosionShell";

/// Shared tokio runtime for protocol work.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("corrosion-io")
            .enable_all()
            .build()
            .expect("failed to start tokio runtime")
    })
}

fn main() -> gtk::glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let app = adw::Application::builder().application_id(APP_ID).build();
    // Matches the icon installed by the .deb/.rpm/AppImage (packaging/icons).
    app.connect_startup(|_| gtk::Window::set_default_icon_name(APP_ID));
    app.connect_activate(|app| window::build(app).present());
    app.run()
}
