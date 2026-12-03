//! The SSH login sequence, run on the tokio runtime.
//!
//! Order of secrets for a method: the secret typed into the connection
//! dialog (if any), then the keyring, then a prompt (up to three tries).
//! A secret typed at a prompt is saved to the keyring only after it worked
//! and only if the user ticked "Remember".
//!
//! If the profile's method is rejected, we fall back like OpenSSH does to
//! keyboard-interactive and then password, if the server offers them. That
//! also covers servers that ask for a second factor after a key.

use std::sync::Arc;

use corrosion_core::{AuthMethod, Error, Result, SessionProfile};
use corrosion_ssh::{AuthOutcome, ConnectOptions, KeyLoadError, SshConnection, load_private_key};
use corrosion_store::SecretKind;

use crate::keyring;
use crate::prompts::{Prompter, SecretRequest};

const MAX_TRIES: usize = 3;

/// Progress lines for the terminal ("Connecting...", "Authenticating...").
pub type Status = async_channel::Sender<String>;

pub struct LoginRequest {
    pub profile: SessionProfile,
    /// Secret typed in the connection dialog, used before the keyring.
    pub initial_secret: Option<String>,
    /// Jump hosts to go through, outermost first (see
    /// [`SessionProfile::jump_chain`]). Each logs in with its own saved
    /// method and keyring secrets.
    pub jumps: Vec<SessionProfile>,
}

/// Log in to `req.profile`, through its jump hosts if it has any.
pub async fn login(req: LoginRequest, prompter: Prompter, status: Status) -> Result<SshConnection> {
    let mut via: Option<Arc<SshConnection>> = None;
    for jump in &req.jumps {
        let _ = status.try_send(format!("Jump host: {}", jump.name));
        let conn = Box::pin(login_one(jump, None, via.take(), &prompter, &status))
            .await
            .map_err(|e| match e {
                Error::AuthFailed => {
                    Error::Connect(format!("could not log in to jump host “{}”", jump.name))
                }
                other => other,
            })?;
        via = Some(Arc::new(conn));
    }
    // Boxed: the login future is deep enough to overflow rustc's layout
    // query limit when nested in the tabs' tasks.
    Box::pin(login_one(
        &req.profile,
        req.initial_secret,
        via,
        &prompter,
        &status,
    ))
    .await
}

async fn login_one(
    profile: &SessionProfile,
    mut initial_secret: Option<String>,
    via: Option<Arc<SshConnection>>,
    prompter: &Prompter,
    status: &Status,
) -> Result<SshConnection> {
    let profile = profile.clone();
    let say = |msg: String| {
        let _ = status.try_send(msg);
    };

    let user = if profile.username.trim().is_empty() {
        local_username()
    } else {
        profile.username.trim().to_owned()
    };
    let opts = ConnectOptions::new(profile.host.trim(), profile.port);
    let verifier = Arc::new(prompter.clone());
    let mut conn = match via {
        Some(jump) => {
            say(format!(
                "Connecting to {}:{} through {}...",
                profile.host,
                profile.port,
                jump.host()
            ));
            SshConnection::connect_via(&opts, verifier, jump).await?
        }
        None => {
            say(format!(
                "Connecting to {}:{}...",
                profile.host, profile.port
            ));
            SshConnection::connect(&opts, verifier).await?
        }
    };

    let ctx = Ctx {
        profile: &profile,
        user: &user,
        prompter,
        status,
    };

    let mut outcome = match &profile.auth {
        AuthMethod::Password => {
            say(format!("Authenticating as {user} with a password..."));
            password(&ctx, &mut conn, initial_secret.take()).await?
        }
        AuthMethod::PublicKey { key_path } => {
            say(format!(
                "Authenticating as {user} with key {}...",
                display_path(key_path)
            ));
            public_key(&ctx, &mut conn, key_path, initial_secret.take()).await?
        }
        AuthMethod::Agent => {
            say(format!("Authenticating as {user} with ssh-agent..."));
            conn.auth_agent(&user).await?
        }
        AuthMethod::KeyboardInteractive => {
            say(format!(
                "Authenticating as {user} (keyboard-interactive)..."
            ));
            conn.auth_keyboard_interactive(&user, prompter).await?
        }
        AuthMethod::Anonymous => conn.auth_none(&user).await?,
    };

    // Fallbacks and second factors.
    for _ in 0..2 {
        if outcome.success() {
            break;
        }
        outcome = if outcome.allows("keyboard-interactive")
            && profile.auth != AuthMethod::KeyboardInteractive
        {
            say("Server asks for keyboard-interactive authentication...".into());
            conn.auth_keyboard_interactive(&user, prompter).await?
        } else if outcome.allows("password") && profile.auth != AuthMethod::Password {
            say("Server asks for a password...".into());
            password(&ctx, &mut conn, None).await?
        } else {
            break;
        };
    }

    if !outcome.success() {
        return Err(Error::AuthFailed);
    }
    say(format!("Logged in as {user}."));
    Ok(conn)
}

struct Ctx<'a> {
    profile: &'a SessionProfile,
    user: &'a str,
    prompter: &'a Prompter,
    status: &'a Status,
}

impl Ctx<'_> {
    fn target(&self) -> String {
        format!("{}@{}", self.user, self.profile.host)
    }

    /// Save a secret the user asked us to remember, and say so if we can't.
    async fn remember(&self, kind: SecretKind, what: &str, secret: &str) {
        let label = format!("CorrosionShell {what} for {}", self.target());
        if !keyring::set(self.profile.id, kind, &label, secret).await {
            let _ = self.status.try_send(format!(
                "Could not save the {what}: no keyring is available. You will be asked again next time."
            ));
        }
    }
}

async fn password(
    ctx: &Ctx<'_>,
    conn: &mut SshConnection,
    typed: Option<String>,
) -> Result<AuthOutcome> {
    let mut error = None;
    let known = match typed.filter(|s| !s.is_empty()) {
        Some(s) => Some(s),
        None => keyring::get(ctx.profile.id, SecretKind::Password).await,
    };
    if let Some(pw) = known {
        let r = conn.auth_password(ctx.user, &pw).await?;
        if r.success() || !r.allows("password") {
            return Ok(r);
        }
        error = Some("The password was rejected, try again.".to_owned());
    }

    let mut last = None;
    for _ in 0..MAX_TRIES {
        let answer = ctx
            .prompter
            .ask_secret(SecretRequest {
                heading: "Password Required".into(),
                body: format!("Enter the password for {}.", ctx.target()),
                label: "Password".into(),
                error: error.take(),
                offer_remember: true,
            })
            .await
            .ok_or(Error::Cancelled)?;
        let r = conn.auth_password(ctx.user, &answer.secret).await?;
        if r.success() {
            if answer.remember {
                ctx.remember(SecretKind::Password, "password", &answer.secret)
                    .await;
            }
            return Ok(r);
        }
        if !r.allows("password") {
            return Ok(r);
        }
        error = Some("Wrong password, try again.".into());
        last = Some(r);
    }
    Ok(last.unwrap_or(AuthOutcome::Failure {
        remaining: Vec::new(),
        partial: false,
    }))
}

async fn public_key(
    ctx: &Ctx<'_>,
    conn: &mut SshConnection,
    path: &std::path::Path,
    typed: Option<String>,
) -> Result<AuthOutcome> {
    let path = expand_tilde(path);
    let key = match load_private_key(&path, None) {
        Ok(key) => key,
        Err(KeyLoadError::NeedsPassphrase) => unlock_key(ctx, &path, typed).await?,
        Err(e) => return Err(Error::Protocol(e.to_string())),
    };
    conn.auth_key(ctx.user, &key).await
}

async fn unlock_key(
    ctx: &Ctx<'_>,
    path: &std::path::Path,
    typed: Option<String>,
) -> Result<corrosion_ssh::LoadedKey> {
    let mut error = None;
    let known = match typed.filter(|s| !s.is_empty()) {
        Some(s) => Some(s),
        None => keyring::get(ctx.profile.id, SecretKind::KeyPassphrase).await,
    };
    if let Some(pp) = known {
        match load_private_key(path, Some(&pp)) {
            Ok(k) => return Ok(k),
            Err(KeyLoadError::WrongPassphrase) => {
                error = Some("The saved passphrase did not unlock the key.".to_owned());
            }
            Err(e) => return Err(Error::Protocol(e.to_string())),
        }
    }
    for _ in 0..MAX_TRIES {
        let answer = ctx
            .prompter
            .ask_secret(SecretRequest {
                heading: "Unlock Private Key".into(),
                body: format!(
                    "Enter the passphrase for {} to log in as {}.",
                    display_path(path),
                    ctx.target()
                ),
                label: "Passphrase".into(),
                error: error.take(),
                offer_remember: true,
            })
            .await
            .ok_or(Error::Cancelled)?;
        match load_private_key(path, Some(&answer.secret)) {
            Ok(k) => {
                if answer.remember {
                    ctx.remember(SecretKind::KeyPassphrase, "key passphrase", &answer.secret)
                        .await;
                }
                return Ok(k);
            }
            Err(KeyLoadError::WrongPassphrase) => {
                error = Some("Wrong passphrase, try again.".into());
            }
            Err(e) => return Err(Error::Protocol(e.to_string())),
        }
    }
    Err(Error::Protocol(format!(
        "could not unlock {} after {MAX_TRIES} tries",
        display_path(path)
    )))
}

pub fn expand_tilde(path: &std::path::Path) -> std::path::PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => std::env::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| path.to_owned()),
        Err(_) => path.to_owned(),
    }
}

pub fn local_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".into())
}

/// Show paths under the home directory as `~/...`.
pub fn display_path(path: &std::path::Path) -> String {
    tilde(&path.display().to_string())
}

/// Replace the home directory with `~` anywhere in `text`.
pub fn tilde(text: &str) -> String {
    match std::env::home_dir() {
        Some(home) if home.as_os_str().len() > 1 => text.replace(&home.display().to_string(), "~"),
        _ => text.to_owned(),
    }
}
