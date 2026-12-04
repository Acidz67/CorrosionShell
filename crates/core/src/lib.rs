//! Shared domain model for CorrosionShell.
//!
//! This crate has no I/O and no GUI dependencies. Protocol crates implement
//! the traits defined here, and the app crate only talks to those traits.

pub mod error;
pub mod profile;
pub mod remote_fs;
pub mod session_tree;
pub mod tunnel;

pub use error::{Error, Result};
pub use profile::{AuthMethod, MAX_JUMPS, Protocol, SessionProfile};
pub use remote_fs::{DirEntry, EntryKind, ProgressFn, RemoteFs};
pub use session_tree::TreeRow;
pub use tunnel::{Tunnel, TunnelKind};
