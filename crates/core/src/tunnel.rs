//! Saved SSH tunnels (port forwards).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunnelKind {
    /// `ssh -L`: listen on this computer, connect to the target from the
    /// server.
    Local,
    /// `ssh -R`: listen on the server, connect to the target from this
    /// computer.
    Remote,
    /// `ssh -D`: a SOCKS4/5 proxy on this computer; each client picks its
    /// own target, reached from the server.
    Dynamic,
}

impl TunnelKind {
    pub const ALL: [TunnelKind; 3] = [TunnelKind::Local, TunnelKind::Remote, TunnelKind::Dynamic];

    pub const fn label(self) -> &'static str {
        match self {
            TunnelKind::Local => "Local forward",
            TunnelKind::Remote => "Remote forward",
            TunnelKind::Dynamic => "Dynamic (SOCKS proxy)",
        }
    }

    /// Whether the tunnel has a fixed target.
    pub const fn has_target(self) -> bool {
        !matches!(self, TunnelKind::Dynamic)
    }
}

/// A port forward over a saved SSH session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tunnel {
    pub id: Uuid,
    pub name: String,
    pub kind: TunnelKind,
    /// The saved SSH session that carries the tunnel (its jump hosts too).
    pub session: Uuid,
    /// Address to listen on: on this computer for local and dynamic
    /// tunnels, on the server for remote ones.
    pub listen_host: String,
    pub listen_port: u16,
    /// Where connections go. Unused for dynamic tunnels.
    #[serde(default)]
    pub target_host: String,
    #[serde(default)]
    pub target_port: u16,
    /// Start when CorrosionShell opens.
    #[serde(default)]
    pub autostart: bool,
}

impl Tunnel {
    pub fn new(kind: TunnelKind, session: Uuid) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            kind,
            session,
            listen_host: "127.0.0.1".into(),
            listen_port: 0,
            target_host: String::new(),
            target_port: 0,
            autostart: false,
        }
    }

    /// One line describing the forward, e.g. `127.0.0.1:8080 → db:5432`.
    pub fn summary(&self) -> String {
        let listen = host_port(&self.listen_host, self.listen_port);
        match self.kind {
            TunnelKind::Local => format!(
                "{listen} → {} (via server)",
                host_port(&self.target_host, self.target_port)
            ),
            TunnelKind::Remote => format!(
                "server {listen} → {} (via this computer)",
                host_port(&self.target_host, self.target_port)
            ),
            TunnelKind::Dynamic => format!("SOCKS proxy on {listen}"),
        }
    }

    /// The equivalent OpenSSH option, e.g. `-L 127.0.0.1:8080:db:5432`.
    pub fn ssh_flag(&self) -> String {
        let listen = format!("{}:{}", bracket(&self.listen_host), self.listen_port);
        let target = format!("{}:{}", bracket(&self.target_host), self.target_port);
        match self.kind {
            TunnelKind::Local => format!("-L {listen}:{target}"),
            TunnelKind::Remote => format!("-R {listen}:{target}"),
            TunnelKind::Dynamic => format!("-D {listen}"),
        }
    }

    /// Why the tunnel cannot be started as configured, if anything.
    pub fn problem(&self) -> Option<&'static str> {
        if self.listen_host.trim().is_empty() {
            return Some("no listen address");
        }
        if self.listen_port == 0 && self.kind != TunnelKind::Remote {
            return Some("no listen port");
        }
        if self.kind.has_target() && (self.target_host.trim().is_empty() || self.target_port == 0) {
            return Some("no target");
        }
        None
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// `host:port`, with IPv6 addresses in brackets.
pub fn host_port(host: &str, port: u16) -> String {
    format!("{}:{port}", bracket(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_and_flags() {
        let mut t = Tunnel::new(TunnelKind::Local, Uuid::nil());
        t.listen_port = 8080;
        t.target_host = "db".into();
        t.target_port = 5432;
        assert_eq!(t.ssh_flag(), "-L 127.0.0.1:8080:db:5432");
        assert_eq!(t.summary(), "127.0.0.1:8080 → db:5432 (via server)");
        assert_eq!(t.problem(), None);

        t.kind = TunnelKind::Dynamic;
        t.listen_host = "::1".into();
        assert_eq!(t.ssh_flag(), "-D [::1]:8080");

        t.kind = TunnelKind::Remote;
        t.target_host = String::new();
        assert_eq!(t.problem(), Some("no target"));
    }
}
