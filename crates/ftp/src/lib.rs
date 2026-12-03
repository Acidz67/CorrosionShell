//! FTP / FTPS file access for CorrosionShell.
//!
//! FTP has one control connection that can only do one thing at a time, so
//! [`FtpFs`] serialises operations behind a mutex. The file browser uses a
//! [`FtpFs::sibling`] (a second login with the same settings) for long
//! transfers, so browsing stays responsive while a file copies.
//!
//! Servers drop idle control connections (often after a few minutes), so
//! the connection is checked with `NOOP` after a quiet spell and re-opened
//! transparently when it has gone away.

use std::future::Future;
use std::io::SeekFrom;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use corrosion_core::{DirEntry, EntryKind, Error, ProgressFn, RemoteFs, Result};
use suppaftp::list::{File, ListParser, PosixPexQuery};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, MutexGuard};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tracing::{debug, warn};

/// Whether to upgrade the control connection to TLS (`AUTH TLS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpSecurity {
    Plain,
    ExplicitTls,
}

/// Everything needed to (re)open a session.
#[derive(Clone)]
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub security: FtpSecurity,
}

impl std::fmt::Debug for FtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("security", &self.security)
            .finish_non_exhaustive()
    }
}

/// Probe the connection with `NOOP` after this long without traffic.
const IDLE_CHECK: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Chunk size for streamed transfers.
const CHUNK: usize = 256 * 1024;

type Stream = AsyncRustlsFtpStream;
type OpFuture<'a, T> = Pin<Box<dyn Future<Output = std::result::Result<T, FtpError>> + Send + 'a>>;

struct Conn {
    stream: Option<Stream>,
    last_used: Instant,
}

pub struct FtpFs {
    config: Arc<FtpConfig>,
    conn: Mutex<Conn>,
}

impl FtpFs {
    /// Connect and log in now, so a wrong password is reported right away.
    pub async fn connect(config: FtpConfig) -> Result<Self> {
        let stream = open(&config).await?;
        debug!("FTP session to {}:{} ready", config.host, config.port);
        Ok(Self {
            config: Arc::new(config),
            conn: Mutex::new(Conn {
                stream: Some(stream),
                last_used: Instant::now(),
            }),
        })
    }

    /// A second session with the same settings. It logs in on first use.
    pub fn sibling(&self) -> Self {
        Self {
            config: self.config.clone(),
            conn: Mutex::new(Conn {
                stream: None,
                last_used: Instant::now(),
            }),
        }
    }

    /// Log out politely. Errors are ignored: the server may be gone already.
    pub async fn quit(&self) {
        let mut conn = self.conn.lock().await;
        if let Some(mut s) = conn.stream.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), s.quit()).await;
        }
    }

    /// A locked, live control connection.
    async fn live(&self) -> Result<MutexGuard<'_, Conn>> {
        let mut conn = self.conn.lock().await;
        let idle = conn.last_used.elapsed() > IDLE_CHECK;
        if idle
            && let Some(s) = conn.stream.as_mut()
            && s.noop().await.is_err()
        {
            debug!("FTP control connection went away; reconnecting");
            conn.stream = None;
        }
        if conn.stream.is_none() {
            conn.stream = Some(open(&self.config).await?);
        }
        conn.last_used = Instant::now();
        Ok(conn)
    }

    /// Run one operation on the live connection. A broken connection is
    /// dropped so the next operation reconnects.
    async fn op<T, F>(&self, f: F) -> Result<T>
    where
        F: for<'a> FnOnce(&'a mut Stream) -> OpFuture<'a, T>,
    {
        let (mut conn, mut stream) = self.checkout().await?;
        let r = f(&mut stream).await;
        Self::checkin(&mut conn, stream, &r);
        r.map_err(map_err)
    }

    /// Lock the session and take its control connection out of the slot
    /// while an operation runs. If the operation is abandoned midway (a
    /// paused or cancelled transfer), the half-used connection is dropped
    /// with it and the next operation logs in afresh, instead of reading
    /// the leftover replies of the old transfer.
    async fn checkout(&self) -> Result<(MutexGuard<'_, Conn>, Stream)> {
        let mut conn = self.live().await?;
        match conn.stream.take() {
            Some(s) => Ok((conn, s)),
            None => Err(Error::Connect("not connected".into())),
        }
    }

    /// Put the control connection back after an operation, unless it broke.
    fn checkin<T>(conn: &mut Conn, stream: Stream, r: &std::result::Result<T, FtpError>) {
        conn.last_used = Instant::now();
        if !matches!(r, Err(e) if is_fatal(e)) {
            conn.stream = Some(stream);
        }
    }
}

/// Open the control connection, upgrade it to TLS if asked, and log in.
async fn open(config: &FtpConfig) -> Result<Stream> {
    let host = config.host.as_str();
    let addr = tokio::net::lookup_host((host, config.port))
        .await?
        .next()
        .ok_or_else(|| Error::Connect(format!("cannot resolve {host}")))?;
    let mut stream = Stream::connect_timeout(addr, CONNECT_TIMEOUT)
        .await
        .map_err(|e| match e {
            FtpError::ConnectionError(io) => Error::Connect(io.to_string()),
            other => Error::Connect(other.to_string()),
        })?;
    // Servers behind NAT often announce a private address for passive
    // data connections; use the control connection's address instead.
    stream.set_passive_nat_workaround(true);

    if config.security == FtpSecurity::ExplicitTls {
        let connector =
            AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(Arc::new(tls_config()?)));
        stream = stream.into_secure(connector, host).await.map_err(|e| {
            let text = e.to_string();
            if text.contains("certificate") || text.contains("Certificate") {
                Error::Connect(format!(
                    "the server's TLS certificate is not trusted by this system ({text})"
                ))
            } else {
                map_err(e)
            }
        })?;
    }

    let (user, password) = if config.user.is_empty() {
        ("anonymous", "anonymous@")
    } else {
        (config.user.as_str(), config.password.as_str())
    };
    stream.login(user, password).await.map_err(|e| match e {
        FtpError::UnexpectedResponse(r) if r.status == Status::NotLoggedIn => Error::AuthFailed,
        other => map_err(other),
    })?;
    stream
        .transfer_type(FileType::Binary)
        .await
        .map_err(map_err)?;
    Ok(stream)
}

/// TLS config trusting the distribution's CA bundle.
fn tls_config() -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        warn!("skipping unreadable system certificate: {e}");
    }
    roots.add_parsable_certificates(native.certs);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Protocol(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Errors after which the control connection cannot be trusted.
fn is_fatal(e: &FtpError) -> bool {
    match e {
        FtpError::ConnectionError(_) => true,
        FtpError::UnexpectedResponse(r) => r.status == Status::NotAvailable,
        _ => false,
    }
}

fn response_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).trim().to_owned()
}

fn map_err(e: FtpError) -> Error {
    match e {
        FtpError::UnexpectedResponse(r) if r.status == Status::FileUnavailable => {
            let text = response_text(&r.body);
            if text.to_ascii_lowercase().contains("permission") {
                Error::PermissionDenied(text)
            } else {
                Error::NotFound(text)
            }
        }
        FtpError::UnexpectedResponse(r) if r.status == Status::NotLoggedIn => Error::AuthFailed,
        FtpError::UnexpectedResponse(r) => Error::Protocol(response_text(&r.body)),
        FtpError::ConnectionError(io) => Error::Io(io),
        other => Error::Protocol(other.to_string()),
    }
}

/// Unix permission bits from a parsed listing line, when it had them.
fn mode_of(f: &File) -> Option<u32> {
    let mut mode = 0;
    for (shift, who) in [
        (6, PosixPexQuery::Owner),
        (3, PosixPexQuery::Group),
        (0, PosixPexQuery::Others),
    ] {
        let bits = u32::from(f.can_read(who)) << 2
            | u32::from(f.can_write(who)) << 1
            | u32::from(f.can_execute(who));
        mode |= bits << shift;
    }
    // DOS listings and MLSD without UNIX.mode report nothing at all.
    (mode != 0).then_some(mode)
}

fn to_entry(f: &File) -> DirEntry {
    let kind = if f.is_directory() {
        EntryKind::Dir
    } else if f.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::File
    };
    DirEntry {
        name: f.name().to_owned(),
        kind,
        size: f.size() as u64,
        modified: Some(f.modified()),
        permissions: mode_of(f),
    }
}

fn parse_listing(lines: &[String], mlsd: bool) -> Vec<DirEntry> {
    lines
        .iter()
        .filter_map(|l| {
            let parsed = if mlsd {
                ListParser::parse_mlsd(l)
            } else {
                File::try_from(l.as_str())
            };
            parsed.ok()
        })
        .filter(|f| f.name() != "." && f.name() != "..")
        .map(|f| to_entry(&f))
        .collect()
}

#[async_trait]
impl RemoteFs for FtpFs {
    async fn home_dir(&self) -> Result<String> {
        self.op(|s| Box::pin(s.pwd())).await
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<DirEntry>> {
        let p = path.to_owned();
        let (lines, mlsd) = self
            .op(move |s| {
                Box::pin(async move {
                    // Prefer machine-readable MLSD (RFC 3659); fall back to LIST.
                    match s.mlsd(Some(&p)).await {
                        Ok(lines) => Ok((lines, true)),
                        Err(FtpError::ConnectionError(e)) => Err(FtpError::ConnectionError(e)),
                        Err(_) => Ok((s.list(Some(&p)).await?, false)),
                    }
                })
            })
            .await?;
        Ok(parse_listing(&lines, mlsd))
    }

    async fn read_file(&self, path: &str) -> Result<Vec<u8>> {
        let p = path.to_owned();
        self.op(move |s| {
            Box::pin(async move {
                let mut transfer = s.retr_as_stream(&p).await?;
                let mut buf = Vec::new();
                transfer
                    .read_to_end(&mut buf)
                    .await
                    .map_err(FtpError::ConnectionError)?;
                transfer.finish().await?;
                Ok(buf)
            })
        })
        .await
    }

    async fn write_file(&self, path: &str, data: &[u8]) -> Result<()> {
        let p = path.to_owned();
        let data = data.to_vec();
        self.op(move |s| {
            Box::pin(async move {
                let mut reader = data.as_slice();
                s.put_file(&p, &mut reader).await.map(drop)
            })
        })
        .await
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        let p = path.to_owned();
        self.op(move |s| Box::pin(async move { s.mkdir(&p).await }))
            .await
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let p = path.to_owned();
        self.op(move |s| Box::pin(async move { s.rm(&p).await }))
            .await
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        let p = path.to_owned();
        self.op(move |s| Box::pin(async move { s.rmdir(&p).await }))
            .await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.op(move |s| Box::pin(async move { s.rename(&from, &to).await }))
            .await
    }

    /// `SITE CHMOD`, which most UNIX FTP servers support.
    async fn set_permissions(&self, path: &str, mode: u32) -> Result<()> {
        let cmd = format!("CHMOD {:o} {path}", mode & 0o7777);
        self.op(move |s| Box::pin(async move { s.site(cmd).await.map(drop) }))
            .await
    }

    /// FTP has no `stat`: try to change into it, then go back.
    async fn is_dir(&self, path: &str) -> Result<bool> {
        let p = path.to_owned();
        self.op(move |s| {
            Box::pin(async move {
                let back = s.pwd().await?;
                match s.cwd(&p).await {
                    Ok(()) => {
                        s.cwd(&back).await?;
                        Ok(true)
                    }
                    Err(FtpError::ConnectionError(e)) => Err(FtpError::ConnectionError(e)),
                    Err(_) => Ok(false),
                }
            })
        })
        .await
    }

    async fn size(&self, path: &str) -> Result<u64> {
        let p = path.to_owned();
        self.op(move |s| Box::pin(async move { s.size(&p).await.map(|n| n as u64) }))
            .await
    }

    async fn download_at(
        &self,
        remote: &str,
        local: &std::path::Path,
        offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let mut dst = if offset == 0 {
            tokio::fs::File::create(local).await?
        } else {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .open(local)
                .await?;
            f.set_len(offset).await?;
            f.seek(SeekFrom::Start(offset)).await?;
            f
        };
        let (mut conn, mut s) = self.checkout().await?;
        let result: std::result::Result<u64, FtpError> = async {
            if offset > 0 {
                s.resume_transfer(to_usize(offset)?).await?;
            }
            let mut src = s.retr_as_stream(remote).await?;
            let mut buf = vec![0u8; CHUNK];
            let mut total = offset;
            progress(total);
            loop {
                let n = src
                    .read(&mut buf)
                    .await
                    .map_err(FtpError::ConnectionError)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])
                    .await
                    .map_err(FtpError::ConnectionError)?;
                total += n as u64;
                progress(total);
            }
            src.finish().await?;
            dst.flush().await.map_err(FtpError::ConnectionError)?;
            Ok(total)
        }
        .await;
        Self::checkin(&mut conn, s, &result);
        result.map_err(map_err)
    }

    async fn upload_at(
        &self,
        local: &std::path::Path,
        remote: &str,
        offset: u64,
        progress: ProgressFn<'_>,
    ) -> Result<u64> {
        let mut src = tokio::fs::File::open(local).await?;
        if offset > 0 {
            src.seek(SeekFrom::Start(offset)).await?;
        }
        let (mut conn, mut s) = self.checkout().await?;
        let result: std::result::Result<u64, FtpError> = async {
            // APPE continues where the partial upload stopped; STOR starts over.
            let mut dst = if offset > 0 {
                s.append_with_stream(remote).await?
            } else {
                s.put_with_stream(remote).await?
            };
            let mut buf = vec![0u8; CHUNK];
            let mut total = offset;
            progress(total);
            loop {
                let n = src
                    .read(&mut buf)
                    .await
                    .map_err(FtpError::ConnectionError)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])
                    .await
                    .map_err(FtpError::ConnectionError)?;
                total += n as u64;
                progress(total);
            }
            dst.finish().await?;
            Ok(total)
        }
        .await;
        Self::checkin(&mut conn, s, &result);
        result.map_err(map_err)
    }
}

fn to_usize(n: u64) -> std::result::Result<usize, FtpError> {
    usize::try_from(n).map_err(|_| {
        FtpError::ConnectionError(std::io::Error::other("offset too large for this platform"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_posix_listing() {
        let lines = vec![
            "drwxr-xr-x 2 ftp ftp 4096 Jan 01 12:00 pub".to_owned(),
            "-rw-r----- 1 ftp ftp 1234 Jan 01 12:00 notes.txt".to_owned(),
            "drwxr-xr-x 2 ftp ftp 4096 Jan 01 12:00 .".to_owned(),
        ];
        let entries = parse_listing(&lines, false);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, EntryKind::Dir);
        assert_eq!(entries[0].permissions, Some(0o755));
        assert_eq!(entries[1].kind, EntryKind::File);
        assert_eq!(entries[1].size, 1234);
        assert_eq!(entries[1].permissions, Some(0o640));
    }

    #[test]
    fn parses_mlsd_listing() {
        let lines =
            vec!["type=file;size=42;modify=20240101120000;UNIX.mode=0644; hello.txt".to_owned()];
        let entries = parse_listing(&lines, true);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].size, 42);
    }

    #[test]
    fn config_debug_hides_password() {
        let c = FtpConfig {
            host: "h".into(),
            port: 21,
            user: "u".into(),
            password: "hunter2".into(),
            security: FtpSecurity::Plain,
        };
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
