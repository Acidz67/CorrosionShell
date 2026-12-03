//! Network quick tools for CorrosionShell.
//!
//! Everything here is plain tokio code with no GUI dependency, so it can be
//! tested on its own:
//!
//! - [`ping`]: ICMP echo through unprivileged ping sockets, falling back to
//!   timing a TCP handshake when the system does not allow ICMP.
//! - [`scan`]: a TCP connect port scanner.
//! - [`dns`]: forward and reverse name lookups.
//! - [`info`]: this computer's interfaces, gateways and DNS servers.

pub mod dns;
pub mod info;
pub mod ping;
pub mod scan;

pub use dns::{resolve, reverse};
pub use info::collect as network_info;
pub use info::{Gateway, Interface, NetInfo};
pub use ping::{PingMethod, PingReply, PingStats, Pinger};
pub use scan::{COMMON_PORTS, PortResult, PortState, parse_ports, service_name};

/// Strip the brackets and whitespace people paste around hosts, such as
/// `[::1]` or ` example.com `.
pub fn clean_host(host: &str) -> &str {
    let h = host.trim();
    h.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(h)
}

/// Split `host:port`, `[v6]:port` or a bare host. A bare IPv6 address is
/// taken as a host with no port.
pub fn split_host_port(target: &str) -> (&str, Option<u16>) {
    let t = target.trim();
    if let Some(rest) = t.strip_prefix('[')
        && let Some((host, after)) = rest.split_once(']')
    {
        return (host, after.strip_prefix(':').and_then(|p| p.parse().ok()));
    }
    match t.rsplit_once(':') {
        // More than one colon without brackets: an IPv6 address.
        Some((host, port)) if !host.contains(':') => match port.parse() {
            Ok(p) => (host, Some(p)),
            Err(_) => (t, None),
        },
        _ => (t, None),
    }
}

#[cfg(test)]
mod tests {
    use super::{clean_host, split_host_port};

    #[test]
    fn splits_host_and_port() {
        assert_eq!(split_host_port("example.com"), ("example.com", None));
        assert_eq!(
            split_host_port(" example.com:443 "),
            ("example.com", Some(443))
        );
        assert_eq!(split_host_port("::1"), ("::1", None));
        assert_eq!(split_host_port("fe80::1:22"), ("fe80::1:22", None));
        assert_eq!(split_host_port("[::1]:2222"), ("::1", Some(2222)));
        assert_eq!(split_host_port("[::1]"), ("::1", None));
        assert_eq!(split_host_port("host:notaport"), ("host:notaport", None));
    }

    #[test]
    fn cleans_hosts() {
        assert_eq!(clean_host(" example.com "), "example.com");
        assert_eq!(clean_host("[::1]"), "::1");
        assert_eq!(clean_host("10.0.0.1"), "10.0.0.1");
    }
}
