//! RDP sessions for CorrosionShell, built on IronRDP.
//!
//! Status: settings model only. The connection loop (IronRDP connector +
//! session + tokio framing) and the GTK framebuffer widget land in
//! milestone 3; see `docs/ARCHITECTURE.md`.

use corrosion_core::{Error, Result};
use ironrdp_connector::DesktopSize;

/// User-facing RDP options stored alongside a session profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdpSettings {
    pub width: u16,
    pub height: u16,
    /// Windows domain, if any.
    pub domain: Option<String>,
    /// Let the desktop resize with the tab (Display Control channel).
    pub dynamic_resize: bool,
    pub clipboard: bool,
}

impl Default for RdpSettings {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            domain: None,
            dynamic_resize: true,
            clipboard: true,
        }
    }
}

impl RdpSettings {
    pub fn desktop_size(&self) -> DesktopSize {
        DesktopSize {
            width: self.width,
            height: self.height,
        }
    }
}

/// Placeholder for the live session handle.
pub struct RdpSession {
    _private: (),
}

impl RdpSession {
    pub async fn connect(
        _host: &str,
        _port: u16,
        _user: &str,
        _password: &str,
        _settings: &RdpSettings,
    ) -> Result<Self> {
        Err(Error::Unsupported("RDP sessions arrive in milestone 3"))
    }
}
