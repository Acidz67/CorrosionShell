//! Ping a host.
//!
//! ICMP echo goes through Linux "ping sockets" (`SOCK_DGRAM` +
//! `IPPROTO_ICMP`), which need no root or capabilities as long as the
//! user's group is inside `net.ipv4.ping_group_range` (the default on most
//! desktop distributions). Where that is off, as in some containers, the
//! pinger times a TCP handshake to a port instead: a reply or a refusal both
//! prove the host is up.

use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::unix::AsyncFd;
use tokio::net::TcpStream;

/// Bytes of payload in each echo request, like `ping`'s default.
const PAYLOAD: usize = 56;

/// How a [`Pinger`] reaches the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingMethod {
    Icmp,
    /// TCP handshake timing to this port.
    Tcp(u16),
}

/// One answered ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingReply {
    pub rtt: Duration,
    /// Bytes in the ICMP reply (0 for TCP).
    pub bytes: usize,
}

pub struct Pinger {
    addr: IpAddr,
    inner: Inner,
}

enum Inner {
    Icmp { sock: AsyncFd<Socket>, v6: bool },
    Tcp { port: u16 },
}

impl Pinger {
    /// Ping `addr` with ICMP when the system allows it, otherwise with TCP
    /// handshakes to `tcp_port`. Must be called on a tokio runtime.
    pub fn new(addr: IpAddr, tcp_port: u16) -> Pinger {
        match icmp_socket(addr) {
            Ok(sock) => Pinger {
                addr,
                inner: Inner::Icmp {
                    sock,
                    v6: addr.is_ipv6(),
                },
            },
            Err(_) => Self::tcp(addr, tcp_port),
        }
    }

    /// Ping `addr` with TCP handshakes to `port` only.
    pub fn tcp(addr: IpAddr, port: u16) -> Pinger {
        Pinger {
            addr,
            inner: Inner::Tcp { port },
        }
    }

    pub fn addr(&self) -> IpAddr {
        self.addr
    }

    pub fn method(&self) -> PingMethod {
        match self.inner {
            Inner::Icmp { .. } => PingMethod::Icmp,
            Inner::Tcp { port } => PingMethod::Tcp(port),
        }
    }

    /// Send ping number `seq` and wait up to `timeout` for its answer.
    /// `Ok(None)` means no answer in time.
    pub async fn ping(&self, seq: u16, timeout: Duration) -> io::Result<Option<PingReply>> {
        match &self.inner {
            Inner::Icmp { sock, v6 } => icmp_ping(sock, *v6, seq, timeout).await,
            Inner::Tcp { port } => tcp_ping(SocketAddr::new(self.addr, *port), timeout).await,
        }
    }
}

fn icmp_socket(addr: IpAddr) -> io::Result<AsyncFd<Socket>> {
    let (domain, proto) = match addr {
        IpAddr::V4(_) => (Domain::IPV4, Protocol::ICMPV4),
        IpAddr::V6(_) => (Domain::IPV6, Protocol::ICMPV6),
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(proto))?;
    sock.set_nonblocking(true)?;
    // Connecting filters replies to this host only; the kernel already
    // filters on our echo identifier.
    sock.connect(&SocketAddr::new(addr, 0).into())?;
    // SAFETY: the socket is owned by the AsyncFd from here on, so its file
    // descriptor stays open and unchanged for the AsyncFd's whole life.
    // Registering needs a tokio runtime; callers run on one.
    unsafe { AsyncFd::register(sock) }.map_err(io::Error::from)
}

/// Build an echo request. The kernel replaces the identifier with the
/// socket's own and fills in the checksum for IPv6; we compute the IPv4 one.
fn echo_request(v6: bool, seq: u16) -> Vec<u8> {
    let mut pkt = vec![0u8; 8 + PAYLOAD];
    pkt[0] = if v6 { 128 } else { 8 };
    pkt[6..8].copy_from_slice(&seq.to_be_bytes());
    for (i, b) in pkt[8..].iter_mut().enumerate() {
        *b = i as u8;
    }
    if !v6 {
        let sum = checksum(&pkt);
        pkt[2..4].copy_from_slice(&sum.to_be_bytes());
    }
    pkt
}

/// The Internet checksum (RFC 1071).
fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = data
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Whether `pkt` (an ICMP message, as ping sockets deliver it without the
/// IP header) is the echo reply for `seq`.
fn is_reply(pkt: &[u8], v6: bool, seq: u16) -> bool {
    let reply_type = if v6 { 129 } else { 0 };
    pkt.len() >= 8 && pkt[0] == reply_type && pkt[6..8] == seq.to_be_bytes()
}

async fn icmp_ping(
    sock: &AsyncFd<Socket>,
    v6: bool,
    seq: u16,
    timeout: Duration,
) -> io::Result<Option<PingReply>> {
    // Drop answers to earlier pings that came in late.
    let mut buf = [0u8; 2048];
    while sock.get_ref().read(&mut buf).is_ok() {}

    let pkt = echo_request(v6, seq);
    let start = Instant::now();
    loop {
        let mut guard = sock.writable().await?;
        match guard.try_io(|s| s.get_ref().send(&pkt)) {
            Ok(res) => {
                res?;
                break;
            }
            Err(_would_block) => continue,
        }
    }

    let wait = async {
        loop {
            let mut guard = sock.readable().await?;
            match guard.try_io(|s| s.get_ref().read(&mut buf)) {
                Ok(Ok(n)) if is_reply(&buf[..n], v6, seq) => {
                    return Ok(PingReply {
                        rtt: start.elapsed(),
                        bytes: n,
                    });
                }
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    };
    match tokio::time::timeout(timeout, wait).await {
        Ok(Ok(reply)) => Ok(Some(reply)),
        Ok(Err(e)) => Err(e),
        Err(_) => Ok(None),
    }
}

async fn tcp_ping(addr: SocketAddr, timeout: Duration) -> io::Result<Option<PingReply>> {
    let start = Instant::now();
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Err(_) => Ok(None),
        Ok(Ok(_)) => Ok(Some(PingReply {
            rtt: start.elapsed(),
            bytes: 0,
        })),
        // A refusal is an answer from the host.
        Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(Some(PingReply {
            rtt: start.elapsed(),
            bytes: 0,
        })),
        Ok(Err(e)) => Err(e),
    }
}

/// Running totals for a ping session.
#[derive(Debug, Default, Clone)]
pub struct PingStats {
    pub sent: u32,
    pub received: u32,
    rtts: Vec<Duration>,
}

impl PingStats {
    pub fn record(&mut self, reply: Option<&PingReply>) {
        self.sent += 1;
        if let Some(r) = reply {
            self.received += 1;
            self.rtts.push(r.rtt);
        }
    }

    pub fn loss_percent(&self) -> f64 {
        if self.sent == 0 {
            return 0.0;
        }
        100.0 * f64::from(self.sent - self.received) / f64::from(self.sent)
    }

    /// Minimum, average and maximum round trip, if anything answered.
    pub fn min_avg_max(&self) -> Option<(Duration, Duration, Duration)> {
        let min = *self.rtts.iter().min()?;
        let max = *self.rtts.iter().max()?;
        let avg = self.rtts.iter().sum::<Duration>() / self.rtts.len() as u32;
        Some((min, avg, max))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_rfc1071_example() {
        // RFC 1071 section 3 example data sums to 0xddf2 before inversion.
        let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&data), !0xddf2);
        // A packet with its checksum filled in sums to zero.
        let pkt = echo_request(false, 7);
        assert_eq!(checksum(&pkt), 0);
    }

    #[test]
    fn matches_replies_by_type_and_seq() {
        let mut reply = echo_request(false, 9);
        reply[0] = 0;
        assert!(is_reply(&reply, false, 9));
        assert!(!is_reply(&reply, false, 10));
        assert!(!is_reply(&echo_request(false, 9), false, 9));
        let mut reply6 = echo_request(true, 3);
        reply6[0] = 129;
        assert!(is_reply(&reply6, true, 3));
    }

    #[test]
    fn stats() {
        let mut s = PingStats::default();
        assert!(s.min_avg_max().is_none());
        let r = |ms| PingReply {
            rtt: Duration::from_millis(ms),
            bytes: 64,
        };
        s.record(Some(&r(10)));
        s.record(None);
        s.record(Some(&r(30)));
        s.record(Some(&r(20)));
        assert_eq!(s.sent, 4);
        assert_eq!(s.received, 3);
        assert_eq!(s.loss_percent(), 25.0);
        let (min, avg, max) = s.min_avg_max().unwrap();
        assert_eq!(
            (min, avg, max),
            (
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30)
            )
        );
    }

    #[tokio::test]
    async fn tcp_ping_counts_refusals_as_answers() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap().port();
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let lo = "127.0.0.1".parse().unwrap();
        for port in [open, closed] {
            let p = Pinger::tcp(lo, port);
            assert_eq!(p.method(), PingMethod::Tcp(port));
            let reply = p.ping(1, Duration::from_secs(2)).await.unwrap();
            assert!(reply.is_some(), "port {port}");
        }
    }

    #[tokio::test]
    async fn pings_loopback_with_whatever_is_allowed() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = Pinger::new(lo, listener.local_addr().unwrap().port());
        for seq in 1..=3 {
            let reply = p.ping(seq, Duration::from_secs(2)).await.unwrap();
            let reply = reply.expect("loopback answers");
            if p.method() == PingMethod::Icmp {
                assert_eq!(reply.bytes, 8 + PAYLOAD);
            }
        }
    }
}
