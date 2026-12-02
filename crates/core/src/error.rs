use thiserror::Error;

/// Errors surfaced to the UI. Protocol crates map their own errors into these.
#[derive(Debug, Error)]
pub enum Error {
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("authentication failed")]
    AuthFailed,
    #[error("host key for {host} was not accepted")]
    HostKeyRejected { host: String },
    /// The server presented a different key than the one recorded in
    /// `known_hosts`. This can mean a man-in-the-middle attack, so it is
    /// never accepted automatically.
    #[error(
        "the host key for {host} has CHANGED (now {fingerprint}); it does not match line {line} of {known_hosts}"
    )]
    HostKeyChanged {
        host: String,
        fingerprint: String,
        known_hosts: String,
        line: usize,
    },
    #[error("cancelled")]
    Cancelled,
    #[error("remote path not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("not supported by this protocol: {0}")]
    Unsupported(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
