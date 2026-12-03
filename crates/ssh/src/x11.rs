//! X11 forwarding (OpenSSH `ssh -Y`).
//!
//! When a shell asks for X11 forwarding, we give the server a random *fake*
//! MIT-MAGIC-COOKIE-1. The server sets `DISPLAY` for the remote programs and
//! sends every X client back to us on an `x11` channel. For each one we read
//! the X11 connection setup, check that it carries the fake cookie, swap in
//! the real cookie of the local display (from `~/.Xauthority` or
//! `$XAUTHORITY`) and then pass bytes through to the local X server. The real
//! cookie never leaves this machine.
//!
//! On Wayland desktops the local X server is XWayland, which GNOME, KDE and
//! most wlroots compositors start for X11 programs and advertise in
//! `DISPLAY`, so nothing special is needed beyond finding that display.

use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, warn};

/// The only X11 authentication scheme we forward.
pub const MIT_COOKIE: &str = "MIT-MAGIC-COOKIE-1";
/// Where local X servers put their sockets.
const X11_UNIX_DIR: &str = "/tmp/.X11-unix";
/// Largest auth name / data we accept in a connection setup.
const MAX_AUTH: usize = 1024;

/// Why X11 forwarding cannot be turned on.
#[derive(Debug, thiserror::Error)]
pub enum X11Error {
    #[error(
        "no local X display was found (DISPLAY is not set and no X server is running; on Wayland, XWayland must be available)"
    )]
    NoDisplay,
    #[error("cannot understand DISPLAY={0:?}")]
    BadDisplay(String),
}

/// Where the local X server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11Socket {
    /// A Unix socket, normally `/tmp/.X11-unix/X<n>`. On Linux the abstract
    /// socket of the same name is tried if the file is missing.
    Unix(PathBuf),
    /// TCP, `host:6000+n`.
    Tcp { host: String, port: u16 },
}

/// A local X display to forward remote programs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11Display {
    /// The `DISPLAY` string this came from, for messages.
    pub name: String,
    pub socket: X11Socket,
    /// Display number, used to find the cookie in the Xauthority file.
    pub number: u32,
    /// Default screen, passed on to the server.
    pub screen: u32,
    /// Xauthority file to read the real cookie from.
    pub xauthority: Option<PathBuf>,
}

impl X11Display {
    /// The display this desktop session uses: `$DISPLAY`, or failing that
    /// the lowest numbered X server socket in `/tmp/.X11-unix` (some Wayland
    /// sessions start XWayland on demand without exporting `DISPLAY` to
    /// every app). The cookie comes from `$XAUTHORITY` or `~/.Xauthority`.
    pub fn from_env() -> Result<Self, X11Error> {
        let mut display = match std::env::var("DISPLAY") {
            Ok(d) if !d.is_empty() => Self::parse(&d)?,
            _ => Self::first_local_server().ok_or(X11Error::NoDisplay)?,
        };
        display.xauthority = std::env::var_os("XAUTHORITY")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".Xauthority")));
        Ok(display)
    }

    /// Parse a `DISPLAY` value: `:0`, `:1.0`, `unix:0`, `localhost:10.0`,
    /// `host.example:0`, `[::1]:0` or `/path/to/socket:0`.
    pub fn parse(value: &str) -> Result<Self, X11Error> {
        let bad = || X11Error::BadDisplay(value.to_owned());
        let (host, rest) = value.rsplit_once(':').ok_or_else(bad)?;
        let (number, screen) = match rest.split_once('.') {
            Some((n, s)) => (n, s.parse().map_err(|_| bad())?),
            None => (rest, 0),
        };
        let number: u32 = number.parse().map_err(|_| bad())?;
        let socket = if host.is_empty() || host == "unix" {
            X11Socket::Unix(Path::new(X11_UNIX_DIR).join(format!("X{number}")))
        } else if host.starts_with('/') {
            // XQuartz-style launchd sockets name the whole path.
            X11Socket::Unix(PathBuf::from(format!("{host}:{number}")))
        } else {
            let port = u16::try_from(6000 + u64::from(number)).map_err(|_| bad())?;
            let host = host.trim_start_matches('[').trim_end_matches(']');
            X11Socket::Tcp {
                host: host.to_owned(),
                port,
            }
        };
        Ok(Self {
            name: value.to_owned(),
            socket,
            number,
            screen,
            xauthority: None,
        })
    }

    fn first_local_server() -> Option<Self> {
        let mut numbers: Vec<u32> = std::fs::read_dir(X11_UNIX_DIR)
            .ok()?
            .filter_map(|e| {
                e.ok()?
                    .file_name()
                    .to_str()?
                    .strip_prefix('X')?
                    .parse()
                    .ok()
            })
            .collect();
        numbers.sort_unstable();
        Self::parse(&format!(":{}", numbers.first()?)).ok()
    }

    /// The real MIT-MAGIC-COOKIE-1 for this display, if the Xauthority file
    /// has one. `None` means "connect without a cookie", which works for X
    /// servers that let local users in by uid (XWayland usually does).
    pub fn cookie(&self) -> Option<Vec<u8>> {
        let path = self.xauthority.as_ref()?;
        let data = std::fs::read(path).ok()?;
        let hostname = local_hostname();
        let local = match &self.socket {
            X11Socket::Unix(_) => true,
            X11Socket::Tcp { host, .. } => {
                matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
                    || Some(host.as_str()) == hostname.as_deref()
            }
        };
        let tcp_addr: Option<Vec<u8>> = match &self.socket {
            X11Socket::Tcp { host, .. } => match host.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(a)) => Some(a.octets().to_vec()),
                Ok(std::net::IpAddr::V6(a)) => Some(a.octets().to_vec()),
                Err(_) => None,
            },
            X11Socket::Unix(_) => None,
        };
        find_cookie(&data, self.number, |family, address| match family {
            FAMILY_WILD => true,
            FAMILY_LOCAL => local && hostname.as_deref().map(str::as_bytes) == Some(address),
            FAMILY_INTERNET | FAMILY_INTERNET6 => tcp_addr.as_deref() == Some(address),
            _ => false,
        })
    }

    /// Open a connection to the local X server.
    pub(crate) async fn connect(&self) -> std::io::Result<Box<dyn Io>> {
        match &self.socket {
            X11Socket::Unix(path) => match tokio::net::UnixStream::connect(path).await {
                Ok(s) => Ok(Box::new(s)),
                Err(e) => connect_abstract(path).map_err(|_| e),
            },
            X11Socket::Tcp { host, port } => {
                let s = tokio::net::TcpStream::connect((host.as_str(), *port)).await?;
                let _ = s.set_nodelay(true);
                Ok(Box::new(s))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn connect_abstract(path: &Path) -> std::io::Result<Box<dyn Io>> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(path.as_os_str().as_bytes())?;
    let s = std::os::unix::net::UnixStream::connect_addr(&addr)?;
    s.set_nonblocking(true)?;
    Ok(Box::new(tokio::net::UnixStream::from_std(s)?))
}

#[cfg(not(target_os = "linux"))]
fn connect_abstract(_: &Path) -> std::io::Result<Box<dyn Io>> {
    Err(std::io::ErrorKind::NotFound.into())
}

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn local_hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
}

const FAMILY_INTERNET: u16 = 0;
const FAMILY_INTERNET6: u16 = 6;
const FAMILY_LOCAL: u16 = 256;
const FAMILY_WILD: u16 = 65535;

/// Walk an Xauthority file (big-endian records of family, address, display
/// number, auth name and auth data) and return the first MIT cookie for
/// display `number` whose family and address `matches`, like Xlib does.
fn find_cookie(data: &[u8], number: u32, matches: impl Fn(u16, &[u8]) -> bool) -> Option<Vec<u8>> {
    fn field<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
        let (len, rest) = data.split_first_chunk::<2>()?;
        let len = u16::from_be_bytes(*len) as usize;
        let value = rest.get(..len)?;
        *data = &rest[len..];
        Some(value)
    }
    let number = number.to_string();
    let mut rest = data;
    while !rest.is_empty() {
        let (family, after) = rest.split_first_chunk::<2>()?;
        rest = after;
        let family = u16::from_be_bytes(*family);
        let address = field(&mut rest)?;
        let display = field(&mut rest)?;
        let name = field(&mut rest)?;
        let cookie = field(&mut rest)?;
        // An empty display number matches every display.
        if (display.is_empty() || display == number.as_bytes())
            && name == MIT_COOKIE.as_bytes()
            && matches(family, address)
        {
            return Some(cookie.to_vec());
        }
    }
    None
}

/// A 16 byte random cookie, hex encoded for the `x11-req` request.
pub(crate) fn fake_cookie() -> std::io::Result<[u8; 16]> {
    use std::io::Read;
    let mut cookie = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut cookie)?;
    Ok(cookie)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What the connection needs to serve incoming `x11` channels.
pub(crate) struct X11Forwarding {
    pub display: X11Display,
    pub fake: [u8; 16],
    pub real: Option<Vec<u8>>,
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// Read the X11 connection setup from `remote`, check the fake cookie and
/// return the setup rewritten to carry `real` (or no auth at all).
async fn rewrite_setup<R: AsyncRead + Unpin>(
    remote: &mut R,
    fake: &[u8],
    real: Option<&[u8]>,
) -> std::io::Result<Vec<u8>> {
    let invalid = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_owned());
    let mut head = [0u8; 12];
    remote.read_exact(&mut head).await?;
    let big = match head[0] {
        b'B' => true,
        b'l' => false,
        _ => return Err(invalid("not an X11 connection")),
    };
    let u16_at = |i: usize| {
        let b = [head[i], head[i + 1]];
        usize::from(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let (name_len, data_len) = (u16_at(6), u16_at(8));
    if name_len > MAX_AUTH || data_len > MAX_AUTH {
        return Err(invalid("X11 auth too long"));
    }
    let mut auth = vec![0u8; pad4(name_len) + pad4(data_len)];
    remote.read_exact(&mut auth).await?;
    let name = &auth[..name_len];
    let data = &auth[pad4(name_len)..pad4(name_len) + data_len];
    // Constant time, so the cookie cannot be guessed byte by byte.
    let same = data.len() == fake.len()
        && data.iter().zip(fake).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    if name != MIT_COOKIE.as_bytes() || !same {
        return Err(invalid("X11 client did not present our cookie"));
    }

    let (name, data): (&[u8], &[u8]) = match real {
        Some(real) => (MIT_COOKIE.as_bytes(), real),
        None => (&[], &[]),
    };
    let put = |v: usize| {
        let v = v as u16;
        if big {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let mut out = Vec::with_capacity(12 + pad4(name.len()) + pad4(data.len()));
    out.extend_from_slice(&head[..6]);
    out.extend_from_slice(&put(name.len()));
    out.extend_from_slice(&put(data.len()));
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name);
    out.resize(12 + pad4(name.len()), 0);
    out.extend_from_slice(data);
    out.resize(12 + pad4(name.len()) + pad4(data.len()), 0);
    Ok(out)
}

/// Serve one forwarded X11 client: check and swap the cookie, then relay.
pub(crate) async fn serve<S>(mut remote: S, fwd: std::sync::Arc<X11Forwarding>, origin: String)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let setup = match rewrite_setup(&mut remote, &fwd.fake, fwd.real.as_deref()).await {
        Ok(s) => s,
        Err(e) => {
            warn!("rejected X11 connection from {origin}: {e}");
            return;
        }
    };
    let mut local = match fwd.display.connect().await {
        Ok(l) => l,
        Err(e) => {
            warn!("cannot reach local X display {}: {e}", fwd.display.name);
            return;
        }
    };
    if let Err(e) = local.write_all(&setup).await {
        warn!("X11 display {}: {e}", fwd.display.name);
        return;
    }
    debug!("X11 client from {origin} connected to {}", fwd.display.name);
    let _ = tokio::io::copy_bidirectional(&mut remote, &mut local).await;
    let _ = remote.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_display_strings() {
        let d = X11Display::parse(":0").unwrap();
        assert_eq!(d.socket, X11Socket::Unix("/tmp/.X11-unix/X0".into()));
        assert_eq!((d.number, d.screen), (0, 0));

        let d = X11Display::parse("unix:1.2").unwrap();
        assert_eq!(d.socket, X11Socket::Unix("/tmp/.X11-unix/X1".into()));
        assert_eq!((d.number, d.screen), (1, 2));

        let d = X11Display::parse("localhost:10.0").unwrap();
        assert_eq!(
            d.socket,
            X11Socket::Tcp {
                host: "localhost".into(),
                port: 6010
            }
        );
        let d = X11Display::parse("[::1]:3").unwrap();
        assert_eq!(
            d.socket,
            X11Socket::Tcp {
                host: "::1".into(),
                port: 6003
            }
        );
        let d = X11Display::parse("/private/tmp/launchd-1/org.xquartz:0").unwrap();
        assert_eq!(
            d.socket,
            X11Socket::Unix("/private/tmp/launchd-1/org.xquartz:0".into())
        );

        for bad in ["", "0", ":x", ":0.x", "host:99999"] {
            assert!(X11Display::parse(bad).is_err(), "{bad}");
        }
    }

    fn record(family: u16, addr: &[u8], num: &str, name: &str, data: &[u8]) -> Vec<u8> {
        let mut v = family.to_be_bytes().to_vec();
        for f in [addr, num.as_bytes(), name.as_bytes(), data] {
            v.extend_from_slice(&(f.len() as u16).to_be_bytes());
            v.extend_from_slice(f);
        }
        v
    }

    #[test]
    fn finds_cookie_in_xauthority() {
        let mut file = record(FAMILY_LOCAL, b"other", "0", MIT_COOKIE, b"wrong-host");
        file.extend(record(
            FAMILY_LOCAL,
            b"box",
            "1",
            MIT_COOKIE,
            b"wrong-display",
        ));
        file.extend(record(
            FAMILY_LOCAL,
            b"box",
            "0",
            "XDM-AUTHORIZATION-1",
            b"x",
        ));
        file.extend(record(FAMILY_LOCAL, b"box", "0", MIT_COOKIE, b"right"));
        let local = |f: u16, a: &[u8]| f == FAMILY_LOCAL && a == b"box";
        assert_eq!(find_cookie(&file, 0, local).as_deref(), Some(&b"right"[..]));
        assert_eq!(find_cookie(&file, 2, local), None);

        // XWayland under mutter writes wildcard entries.
        let wild = record(FAMILY_WILD, b"", "0", MIT_COOKIE, b"wild");
        assert_eq!(
            find_cookie(&wild, 0, |f, _| f == FAMILY_WILD).as_deref(),
            Some(&b"wild"[..])
        );
        // Truncated files do not panic.
        assert_eq!(find_cookie(&file[..file.len() - 3], 0, local), None);
    }

    fn setup(order: u8, name: &str, data: &[u8]) -> Vec<u8> {
        let put = |v: u16| {
            if order == b'B' {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let mut v = vec![order, 0];
        v.extend_from_slice(&put(11));
        v.extend_from_slice(&put(0));
        v.extend_from_slice(&put(name.len() as u16));
        v.extend_from_slice(&put(data.len() as u16));
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(name.as_bytes());
        v.resize(12 + pad4(name.len()), 0);
        v.extend_from_slice(data);
        v.resize(12 + pad4(name.len()) + pad4(data.len()), 0);
        v
    }

    #[tokio::test]
    async fn swaps_fake_cookie_for_real_one() {
        let fake = [7u8; 16];
        for order in *b"Bl" {
            let input = setup(order, MIT_COOKIE, &fake);
            let out = rewrite_setup(&mut &input[..], &fake, Some(&[9u8; 16]))
                .await
                .unwrap();
            assert_eq!(out, setup(order, MIT_COOKIE, &[9u8; 16]));

            // No real cookie: strip auth entirely.
            let out = rewrite_setup(&mut &input[..], &fake, None).await.unwrap();
            assert_eq!(out, setup(order, "", &[]));
        }
    }

    #[tokio::test]
    async fn rejects_wrong_cookie() {
        let fake = [7u8; 16];
        let mut wrong = fake;
        wrong[15] = 8;
        for input in [
            setup(b'l', MIT_COOKIE, &wrong),
            setup(b'l', MIT_COOKIE, &fake[..8]),
            setup(b'l', "", &[]),
            setup(b'l', "XDM-AUTHORIZATION-1", &fake),
            b"GET / HTTP/1.1\r\n".to_vec(),
        ] {
            assert!(rewrite_setup(&mut &input[..], &fake, None).await.is_err());
        }
    }
}
