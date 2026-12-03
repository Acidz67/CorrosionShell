//! TCP connect port scanner.
//!
//! Each port gets a full TCP handshake attempt, the same as any client
//! connecting, so it needs no privileges. A handshake that completes is
//! open, a refusal is closed, and silence until the timeout is filtered
//! (usually a firewall dropping the packets).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::net::TcpStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    Open,
    Closed,
    Filtered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortResult {
    pub port: u16,
    pub state: PortState,
    /// Handshake time for open ports.
    pub rtt: Option<Duration>,
}

/// Ports worth checking first on a typical server.
pub const COMMON_PORTS: &[u16] = &[
    20, 21, 22, 23, 25, 53, 80, 110, 111, 135, 139, 143, 389, 443, 445, 465, 587, 636, 873, 993,
    995, 1433, 1521, 2049, 2222, 3000, 3306, 3389, 5000, 5432, 5900, 5985, 6379, 8000, 8080, 8443,
    8888, 9000, 9090, 9200, 11211, 27017,
];

/// The usual service on `port`, if it is a well-known one.
pub fn service_name(port: u16) -> Option<&'static str> {
    Some(match port {
        20 => "ftp-data",
        21 => "ftp",
        22 => "ssh",
        23 => "telnet",
        25 => "smtp",
        53 => "dns",
        67 | 68 => "dhcp",
        69 => "tftp",
        80 => "http",
        88 => "kerberos",
        110 => "pop3",
        111 => "rpcbind",
        119 => "nntp",
        123 => "ntp",
        135 => "msrpc",
        137..=139 => "netbios",
        143 => "imap",
        161 | 162 => "snmp",
        179 => "bgp",
        389 => "ldap",
        443 => "https",
        445 => "smb",
        465 => "smtps",
        514 => "syslog",
        515 => "printer",
        548 => "afp",
        554 => "rtsp",
        587 => "submission",
        631 => "ipp",
        636 => "ldaps",
        873 => "rsync",
        989 | 990 => "ftps",
        993 => "imaps",
        995 => "pop3s",
        1080 => "socks",
        1194 => "openvpn",
        1433 => "mssql",
        1521 => "oracle",
        1723 => "pptp",
        1883 => "mqtt",
        2049 => "nfs",
        2222 => "ssh-alt",
        2375 | 2376 => "docker",
        3000 => "dev-http",
        3128 => "squid",
        3306 => "mysql",
        3389 => "rdp",
        3690 => "svn",
        4369 => "epmd",
        5000 => "upnp/dev-http",
        5060 | 5061 => "sip",
        5353 => "mdns",
        5432 => "postgresql",
        5672 => "amqp",
        5900..=5909 => "vnc",
        5985 => "winrm",
        5986 => "winrm-https",
        6379 => "redis",
        6443 => "kubernetes",
        6667 => "irc",
        8000 => "http-alt",
        8080 => "http-proxy",
        8443 => "https-alt",
        8883 => "mqtts",
        8888 => "http-alt",
        9000 => "http-alt",
        9090 => "web-console",
        9100 => "jetdirect",
        9200 => "elasticsearch",
        9418 => "git",
        10000 => "webmin",
        11211 => "memcached",
        25565 => "minecraft",
        27017 => "mongodb",
        51820 => "wireguard",
        _ => return None,
    })
}

/// Parse a port list such as `22, 80, 443, 8000-8100`. The result is
/// sorted with duplicates removed.
pub fn parse_ports(spec: &str) -> Result<Vec<u16>, String> {
    let mut ports = Vec::new();
    for part in spec.split([',', ' ', '\t', '\n']).filter(|p| !p.is_empty()) {
        let port = |s: &str| -> Result<u16, String> {
            match s.trim().parse::<u16>() {
                Ok(0) | Err(_) => Err(format!("“{s}” is not a port (1–65535)")),
                Ok(p) => Ok(p),
            }
        };
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (port(a)?, port(b)?);
                if a > b {
                    return Err(format!("range {a}-{b} runs backwards"));
                }
                ports.extend(a..=b);
            }
            None => ports.push(port(part)?),
        }
    }
    ports.sort_unstable();
    ports.dedup();
    if ports.is_empty() {
        return Err("no ports given".into());
    }
    Ok(ports)
}

/// Check one port.
pub async fn probe(ip: IpAddr, port: u16, timeout: Duration) -> PortResult {
    let start = Instant::now();
    let (state, rtt) =
        match tokio::time::timeout(timeout, TcpStream::connect(SocketAddr::new(ip, port))).await {
            Ok(Ok(_)) => (PortState::Open, Some(start.elapsed())),
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => (PortState::Closed, None),
            // Unreachable and the like: nothing answered for this port.
            Ok(Err(_)) | Err(_) => (PortState::Filtered, None),
        };
    PortResult { port, state, rtt }
}

/// Check `ports` on `ip`, `concurrency` at a time, calling `on_result` as
/// each finishes (in completion order, not port order).
pub async fn scan(
    ip: IpAddr,
    ports: Vec<u16>,
    timeout: Duration,
    concurrency: usize,
    mut on_result: impl FnMut(PortResult),
) {
    let mut results = futures::stream::iter(ports)
        .map(|port| probe(ip, port, timeout))
        .buffer_unordered(concurrency.max(1));
    while let Some(r) = results.next().await {
        on_result(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_lists() {
        assert_eq!(
            parse_ports("443, 22,80 20-22").unwrap(),
            vec![20, 21, 22, 80, 443]
        );
        assert_eq!(parse_ports("65535").unwrap(), vec![65535]);
        assert_eq!(parse_ports("1-1024").unwrap().len(), 1024);
        assert!(parse_ports("").is_err());
        assert!(parse_ports("0").is_err());
        assert!(parse_ports("70000").is_err());
        assert!(parse_ports("100-10").is_err());
        assert!(parse_ports("ssh").is_err());
    }

    #[test]
    fn names_services() {
        assert_eq!(service_name(22), Some("ssh"));
        assert_eq!(service_name(3389), Some("rdp"));
        assert_eq!(service_name(5901), Some("vnc"));
        assert_eq!(service_name(4), None);
        for p in COMMON_PORTS {
            assert!(service_name(*p).is_some(), "port {p} has no name");
        }
    }

    #[tokio::test]
    async fn finds_open_and_closed_ports() {
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open_port = open.local_addr().unwrap().port();
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let mut seen = Vec::new();
        scan(
            "127.0.0.1".parse().unwrap(),
            vec![open_port, closed_port],
            Duration::from_secs(2),
            8,
            |r| seen.push(r),
        )
        .await;
        seen.sort_by_key(|r| r.port != open_port);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].state, PortState::Open);
        assert!(seen[0].rtt.is_some());
        assert_eq!(seen[1].state, PortState::Closed);
    }
}
