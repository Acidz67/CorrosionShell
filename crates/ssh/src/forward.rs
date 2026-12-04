//! Port forwarding over an [`SshConnection`]: local (`ssh -L`), remote
//! (`ssh -R`) and dynamic SOCKS (`ssh -D`).
//!
//! The loops here run until their future is dropped. Each client
//! connection runs in a [`JoinSet`] owned by the loop, so dropping the loop
//! also drops every open connection.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use corrosion_core::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::connection::SshConnection;

/// Connection counters for one tunnel, shared with the UI.
#[derive(Debug, Default)]
pub struct ForwardStats {
    active: AtomicUsize,
    total: AtomicU64,
    bytes: AtomicU64,
}

impl ForwardStats {
    /// Connections open right now.
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// Connections since the tunnel started.
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Bytes moved in both directions, for finished connections.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn open(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
        ActiveGuard(self.clone())
    }
}

struct ActiveGuard(Arc<ForwardStats>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Remote forward targets by the port bound on the server.
pub(crate) type RemoteForwards = Arc<Mutex<HashMap<u32, (String, u16, Arc<ForwardStats>)>>>;

/// Copy both ways until either side closes, then count the bytes.
async fn pipe<A, B>(mut a: A, mut b: B, stats: &ForwardStats)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::io::copy_bidirectional(&mut a, &mut b).await {
        Ok((up, down)) => {
            stats.bytes.fetch_add(up + down, Ordering::Relaxed);
        }
        Err(e) => debug!("forwarded connection ended: {e}"),
    }
}

/// A connection the server sent us for a remote forward: connect to the
/// local target and pass the bytes along.
pub(crate) async fn bridge_to_local(
    channel: crate::TcpChannel,
    host: String,
    port: u16,
    stats: Arc<ForwardStats>,
) {
    let _guard = stats.open();
    match TcpStream::connect((host.as_str(), port)).await {
        Ok(tcp) => {
            let _ = tcp.set_nodelay(true);
            pipe(channel, tcp, &stats).await;
        }
        Err(e) => warn!("remote forward: cannot connect to {host}:{port}: {e}"),
    }
}

/// Accept connections on `listener` and send each to `target_host:target_port`
/// from the server (`ssh -L`). Runs until dropped.
pub async fn run_local_forward(
    conn: Arc<SshConnection>,
    listener: TcpListener,
    target_host: String,
    target_port: u16,
    stats: Arc<ForwardStats>,
) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        let (tcp, peer) = accept(&listener, &mut clients).await?;
        let (conn, host, stats) = (conn.clone(), target_host.clone(), stats.clone());
        clients.spawn(async move {
            let _guard = stats.open();
            let peer_ip = peer.ip().to_string();
            match conn
                .open_direct_tcpip(&host, target_port, &peer_ip, peer.port())
                .await
            {
                Ok(channel) => pipe(tcp, channel, &stats).await,
                Err(e) => warn!("local forward: server could not reach {host}:{target_port}: {e}"),
            }
        });
    }
}

/// Run a SOCKS4/4a/5 proxy on `listener`; each client's target is reached
/// from the server (`ssh -D`). Runs until dropped.
pub async fn run_socks_proxy(
    conn: Arc<SshConnection>,
    listener: TcpListener,
    stats: Arc<ForwardStats>,
) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        let (mut tcp, peer) = accept(&listener, &mut clients).await?;
        let (conn, stats) = (conn.clone(), stats.clone());
        clients.spawn(async move {
            let _guard = stats.open();
            let request = match socks_handshake(&mut tcp).await {
                Ok(r) => r,
                Err(e) => {
                    debug!("SOCKS client {peer}: {e}");
                    return;
                }
            };
            let peer_ip = peer.ip().to_string();
            match conn
                .open_direct_tcpip(&request.host, request.port, &peer_ip, peer.port())
                .await
            {
                Ok(channel) => {
                    if request.reply(&mut tcp, true).await.is_ok() {
                        pipe(tcp, channel, &stats).await;
                    }
                }
                Err(e) => {
                    debug!(
                        "SOCKS: server could not reach {}:{}: {e}",
                        request.host, request.port
                    );
                    let _ = request.reply(&mut tcp, false).await;
                }
            }
        });
    }
}

/// Accept the next client while reaping finished ones.
async fn accept(
    listener: &TcpListener,
    clients: &mut JoinSet<()>,
) -> Result<(TcpStream, SocketAddr)> {
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (tcp, peer) = accepted.map_err(Error::Io)?;
                let _ = tcp.set_nodelay(true);
                return Ok((tcp, peer));
            }
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

/// Which SOCKS version the client spoke, so the reply matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocksVersion {
    V4,
    V5,
}

/// A parsed SOCKS CONNECT request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SocksRequest {
    pub host: String,
    pub port: u16,
    version: SocksVersion,
}

impl SocksRequest {
    /// Tell the client whether the connection was made.
    async fn reply<S: AsyncWrite + Unpin>(&self, s: &mut S, ok: bool) -> std::io::Result<()> {
        match self.version {
            // VN=0, CD=90 granted / 91 rejected, then an ignored address.
            SocksVersion::V4 => {
                s.write_all(&[0, if ok { 90 } else { 91 }, 0, 0, 0, 0, 0, 0])
                    .await
            }
            // VER, REP (0 ok / 5 refused), RSV, ATYP=IPv4, 0.0.0.0:0.
            SocksVersion::V5 => {
                s.write_all(&[5, if ok { 0 } else { 5 }, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
            }
        }
    }
}

fn bad(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_owned())
}

/// Read a SOCKS4, SOCKS4a or SOCKS5 CONNECT request. SOCKS5 offers only
/// "no authentication": the proxy is meant for this computer.
pub(crate) async fn socks_handshake<S>(s: &mut S) -> std::io::Result<SocksRequest>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match s.read_u8().await? {
        4 => {
            let cmd = s.read_u8().await?;
            let port = s.read_u16().await?;
            let mut ip = [0u8; 4];
            s.read_exact(&mut ip).await?;
            read_cstring(s).await?; // user id, ignored
            if cmd != 1 {
                let _ = s.write_all(&[0, 91, 0, 0, 0, 0, 0, 0]).await;
                return Err(bad("only SOCKS4 CONNECT is supported"));
            }
            // SOCKS4a: 0.0.0.x (x != 0) means a host name follows.
            let host = if ip[..3] == [0, 0, 0] && ip[3] != 0 {
                read_cstring(s).await?
            } else {
                Ipv4Addr::from(ip).to_string()
            };
            Ok(SocksRequest {
                host,
                port,
                version: SocksVersion::V4,
            })
        }
        5 => {
            let n = s.read_u8().await?;
            let mut methods = vec![0u8; n.into()];
            s.read_exact(&mut methods).await?;
            if !methods.contains(&0) {
                s.write_all(&[5, 0xff]).await?;
                return Err(bad("SOCKS5 client wants authentication"));
            }
            s.write_all(&[5, 0]).await?;

            let mut head = [0u8; 4];
            s.read_exact(&mut head).await?;
            let [ver, cmd, _, atyp] = head;
            if ver != 5 {
                return Err(bad("bad SOCKS5 request"));
            }
            let host = match atyp {
                1 => {
                    let mut ip = [0u8; 4];
                    s.read_exact(&mut ip).await?;
                    IpAddr::from(ip).to_string()
                }
                3 => {
                    let len = s.read_u8().await?;
                    let mut name = vec![0u8; len.into()];
                    s.read_exact(&mut name).await?;
                    String::from_utf8(name).map_err(|_| bad("host name is not UTF-8"))?
                }
                4 => {
                    let mut ip = [0u8; 16];
                    s.read_exact(&mut ip).await?;
                    Ipv6Addr::from(ip).to_string()
                }
                _ => {
                    s.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                    return Err(bad("unknown SOCKS5 address type"));
                }
            };
            let port = s.read_u16().await?;
            if cmd != 1 {
                // 7 = command not supported (BIND, UDP ASSOCIATE).
                s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                return Err(bad("only SOCKS5 CONNECT is supported"));
            }
            Ok(SocksRequest {
                host,
                port,
                version: SocksVersion::V5,
            })
        }
        _ => Err(bad("not a SOCKS client")),
    }
}

async fn read_cstring<S: AsyncRead + Unpin>(s: &mut S) -> std::io::Result<String> {
    let mut out = Vec::new();
    loop {
        match s.read_u8().await? {
            0 => break,
            b if out.len() < 255 => out.push(b),
            _ => return Err(bad("SOCKS4 field too long")),
        }
    }
    String::from_utf8(out).map_err(|_| bad("SOCKS4 field is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn handshake(input: &[u8]) -> (std::io::Result<SocksRequest>, Vec<u8>) {
        let (mut client, mut server) = tokio::io::duplex(1024);
        client.write_all(input).await.unwrap();
        let result = socks_handshake(&mut server).await;
        drop(server);
        let mut written = Vec::new();
        client.read_to_end(&mut written).await.unwrap();
        (result, written)
    }

    #[tokio::test]
    async fn socks5_domain() {
        let mut msg = vec![5, 1, 0, 5, 1, 0, 3, 11];
        msg.extend_from_slice(b"example.com");
        msg.extend_from_slice(&443u16.to_be_bytes());
        let (r, written) = handshake(&msg).await;
        let r = r.unwrap();
        assert_eq!((r.host.as_str(), r.port), ("example.com", 443));
        assert_eq!(written, [5, 0]);
    }

    #[tokio::test]
    async fn socks5_ipv6_and_auth_only() {
        let mut msg = vec![5, 1, 0, 5, 1, 0, 4];
        msg.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        msg.extend_from_slice(&22u16.to_be_bytes());
        let r = handshake(&msg).await.0.unwrap();
        assert_eq!((r.host.as_str(), r.port), ("::1", 22));

        // Only username/password offered: refused.
        let (r, written) = handshake(&[5, 1, 2]).await;
        assert!(r.is_err());
        assert_eq!(written, [5, 0xff]);
    }

    #[tokio::test]
    async fn socks5_bind_is_refused() {
        let (r, written) = handshake(&[5, 1, 0, 5, 2, 0, 1, 10, 0, 0, 1, 0, 80]).await;
        assert!(r.is_err());
        assert_eq!(written[2..4], [5, 7]);
    }

    #[tokio::test]
    async fn socks4_and_4a() {
        let mut msg = vec![4, 1, 0, 80, 10, 1, 2, 3];
        msg.extend_from_slice(b"me\0");
        let r = handshake(&msg).await.0.unwrap();
        assert_eq!((r.host.as_str(), r.port), ("10.1.2.3", 80));

        let mut msg = vec![4, 1, 0x1f, 0x90, 0, 0, 0, 1, 0];
        msg.extend_from_slice(b"intranet.local\0");
        let r = handshake(&msg).await.0.unwrap();
        assert_eq!((r.host.as_str(), r.port), ("intranet.local", 8080));
        assert_eq!(r.version, SocksVersion::V4);
    }

    #[tokio::test]
    async fn garbage_is_rejected() {
        assert!(handshake(b"GET / HTTP/1.1\r\n").await.0.is_err());
    }
}
