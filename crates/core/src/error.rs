use thiserror::Error;

/// Errors surfaced to the UI. Protocol crates map their own errors into these.
#[derive(Debug, Error)]
pub enum Error {
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("authentication failed")]
    AuthFailed,
    #[error("host key for {host} is unknown or has changed")]
    HostKeyRejected { host: String },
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
