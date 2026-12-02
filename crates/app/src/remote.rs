//! Opening saved sessions in tabs.

use corrosion_core::{AuthMethod, Protocol, SessionProfile};
use corrosion_ssh::{Credentials, HostKeyPolicy, SshConnection};
use corrosion_store::{SecretKind, SecretStore};
use gtk::glib;
use vte::prelude::*;

use crate::terminal;

pub fn open_session(tab_view: &adw::TabView, profile: SessionProfile) {
    match profile.protocol {
        Protocol::Ssh => open_ssh(tab_view, profile),
        other => {
            let page = adw::StatusPage::builder()
                .icon_name("dialog-information-symbolic")
                .title(&profile.name)
                .description(format!("{other:?} sessions are not wired into the UI yet."))
                .build();
            let tab = tab_view.append(&page);
            tab.set_title(&profile.name);
            tab_view.set_selected_page(&tab);
        }
    }
}

fn open_ssh(tab_view: &adw::TabView, profile: SessionProfile) {
    let term = terminal::new_remote_terminal();
    let tab = tab_view.append(&term);
    tab.set_title(&profile.name);
    tab.set_loading(true);
    tab_view.set_selected_page(&tab);
    term.feed(format!("Connecting to {}:{}...\r\n", profile.host, profile.port).as_bytes());

    let (tx, rx) = async_channel::bounded(1);
    crate::runtime().spawn(async move {
        let result = async {
            let creds = resolve_credentials(&profile).await?;
            let conn = SshConnection::connect(
                &profile.host,
                profile.port,
                &profile.username,
                creds,
                // TODO(milestone 1): prompt the user before accepting a new key.
                HostKeyPolicy::Strict,
            )
            .await?;
            let shell = conn.open_shell(80, 24).await?;
            // Keep the connection alive for as long as the shell runs.
            Ok::<_, corrosion_core::Error>((conn, shell))
        }
        .await;
        let _ = tx.send(result).await;
    });

    glib::spawn_future_local(async move {
        let Ok(result) = rx.recv().await else { return };
        tab.set_loading(false);
        match result {
            Ok((conn, (shell, events))) => terminal::attach_remote(&term, shell, events, conn),
            Err(e) => term.feed(format!("\r\nError: {e}\r\n").as_bytes()),
        }
    });
}

async fn resolve_credentials(profile: &SessionProfile) -> corrosion_core::Result<Credentials> {
    let secret = |kind| async move {
        match SecretStore::open().await {
            Ok(store) => store.get(profile.id, kind).await.ok().flatten(),
            Err(e) => {
                tracing::warn!("keyring unavailable: {e}");
                None
            }
        }
    };
    Ok(match &profile.auth {
        AuthMethod::Password => Credentials::Password(
            secret(SecretKind::Password)
                .await
                // TODO(milestone 1): password prompt dialog.
                .ok_or(corrosion_core::Error::AuthFailed)?,
        ),
        AuthMethod::PublicKey { key_path } => Credentials::PrivateKey {
            path: key_path.clone(),
            passphrase: secret(SecretKind::KeyPassphrase).await,
        },
        AuthMethod::Anonymous => Credentials::None,
        AuthMethod::Agent | AuthMethod::KeyboardInteractive => {
            return Err(corrosion_core::Error::Unsupported(
                "agent / keyboard-interactive auth",
            ));
        }
    })
}
