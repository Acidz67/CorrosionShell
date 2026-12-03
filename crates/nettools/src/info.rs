//! This computer's network setup: interfaces, default gateways and DNS
//! servers. Read from `getifaddrs`, `/proc` and `/sys`, so it works inside
//! a Flatpak sandbox with network access.

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use nix::ifaddrs::getifaddrs;
use nix::net::if_::InterfaceFlags;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub up: bool,
    pub loopback: bool,
    pub mac: Option<String>,
    /// Addresses with their prefix length.
    pub ipv4: Vec<(Ipv4Addr, u8)>,
    pub ipv6: Vec<(Ipv6Addr, u8)>,
    pub mtu: Option<u32>,
    /// Link speed, where the driver reports one.
    pub speed_mbps: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gateway {
    pub interface: String,
    pub addr: IpAddr,
}

#[derive(Debug, Clone, Default)]
pub struct NetInfo {
    pub hostname: Option<String>,
    pub interfaces: Vec<Interface>,
    pub gateways: Vec<Gateway>,
    pub dns_servers: Vec<IpAddr>,
    pub dns_search: Vec<String>,
}

/// Gather everything. Parts that cannot be read are left empty.
pub fn collect() -> NetInfo {
    let read = |p: &str| fs::read_to_string(p).unwrap_or_default();
    let mut gateways = parse_route_v4(&read("/proc/net/route"));
    gateways.extend(parse_route_v6(&read("/proc/net/ipv6_route")));

    let (mut dns_servers, mut dns_search) = parse_resolv_conf(&read("/etc/resolv.conf"));
    // With systemd-resolved, resolv.conf only names its local stub; the
    // real upstream servers are listed in its own copy.
    if !dns_servers.is_empty() && dns_servers.iter().all(IpAddr::is_loopback) {
        let (upstream, search) = parse_resolv_conf(&read("/run/systemd/resolve/resolv.conf"));
        if !upstream.is_empty() {
            dns_servers = upstream;
            if dns_search.is_empty() {
                dns_search = search;
            }
        }
    }

    NetInfo {
        hostname: nix::unistd::gethostname()
            .ok()
            .map(|h| h.to_string_lossy().into_owned()),
        interfaces: interfaces(),
        gateways,
        dns_servers,
        dns_search,
    }
}

/// Network interfaces, physical ones first, then by name.
pub fn interfaces() -> Vec<Interface> {
    let mut by_name: BTreeMap<String, Interface> = BTreeMap::new();
    let Ok(addrs) = getifaddrs() else {
        return Vec::new();
    };
    for a in addrs {
        let iface = by_name
            .entry(a.interface_name.clone())
            .or_insert_with(|| Interface {
                name: a.interface_name.clone(),
                ..Default::default()
            });
        iface.up |= a.flags.contains(InterfaceFlags::IFF_UP)
            && a.flags.contains(InterfaceFlags::IFF_RUNNING);
        iface.loopback |= a.flags.contains(InterfaceFlags::IFF_LOOPBACK);
        let Some(addr) = a.address else { continue };
        let prefix = |mask: Option<u128>| mask.map_or(0, |m| m.count_ones() as u8);
        if let Some(v4) = addr.as_sockaddr_in() {
            let mask = a
                .netmask
                .as_ref()
                .and_then(|m| m.as_sockaddr_in())
                .map(|m| u128::from(m.ip().to_bits()));
            iface.ipv4.push((v4.ip(), prefix(mask)));
        } else if let Some(v6) = addr.as_sockaddr_in6() {
            let mask = a
                .netmask
                .as_ref()
                .and_then(|m| m.as_sockaddr_in6())
                .map(|m| m.ip().to_bits());
            iface.ipv6.push((v6.ip(), prefix(mask)));
        } else if let Some(link) = addr.as_link_addr()
            && let Some(mac) = link.addr()
            && mac != [0; 6]
        {
            iface.mac = Some(
                mac.iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(":"),
            );
        }
    }
    let mut list: Vec<Interface> = by_name.into_values().collect();
    for iface in &mut list {
        let sys = |f: &str| {
            fs::read_to_string(format!("/sys/class/net/{}/{f}", iface.name))
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
        };
        iface.mtu = sys("mtu").and_then(|v| u32::try_from(v).ok());
        // Virtual links report -1 or nothing.
        iface.speed_mbps = sys("speed").and_then(|v| u32::try_from(v).ok());
    }
    list.sort_by_key(|i| (i.loopback, !i.up, i.name.clone()));
    list
}

/// Default routes from `/proc/net/route`.
fn parse_route_v4(text: &str) -> Vec<Gateway> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            // Iface Destination Gateway Flags ... Mask
            if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" {
                return None;
            }
            let gw = u32::from_str_radix(f[2], 16).ok()?;
            if gw == 0 {
                return None;
            }
            // The kernel prints the address in host (little-endian) order.
            Some(Gateway {
                interface: f[0].to_string(),
                addr: IpAddr::V4(Ipv4Addr::from(gw.swap_bytes())),
            })
        })
        .collect()
}

/// Default routes from `/proc/net/ipv6_route`.
fn parse_route_v6(text: &str) -> Vec<Gateway> {
    let mut out: Vec<Gateway> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // dest dest_len src src_len next_hop metric refcnt use flags iface
        if f.len() < 10 || f[1] != "00" || f[0].chars().any(|c| c != '0') {
            continue;
        }
        let Ok(hop) = u128::from_str_radix(f[4], 16) else {
            continue;
        };
        if hop == 0 || f[9] == "lo" {
            continue;
        }
        let gw = Gateway {
            interface: f[9].to_string(),
            addr: IpAddr::V6(Ipv6Addr::from(hop)),
        };
        if !out.contains(&gw) {
            out.push(gw);
        }
    }
    out
}

/// Name servers and search domains from a resolv.conf.
fn parse_resolv_conf(text: &str) -> (Vec<IpAddr>, Vec<String>) {
    let mut servers = Vec::new();
    let mut search = Vec::new();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("");
        let mut words = line.split_whitespace();
        match words.next() {
            Some("nameserver") => {
                // Scoped IPv6 servers look like fe80::1%eth0.
                if let Some(ip) = words
                    .next()
                    .and_then(|w| w.split('%').next())
                    .and_then(|w| w.parse().ok())
                {
                    servers.push(ip);
                }
            }
            Some("search") | Some("domain") => {
                search.extend(words.filter(|w| *w != ".").map(str::to_string));
            }
            _ => {}
        }
    }
    search.dedup();
    (servers, search)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv4_default_route() {
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                    eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                    eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(
            parse_route_v4(text),
            vec![Gateway {
                interface: "eth0".into(),
                addr: "192.168.1.1".parse().unwrap()
            }]
        );
    }

    #[test]
    fn parses_ipv6_default_route() {
        let text = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003 wlan0
fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 wlan0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo
";
        assert_eq!(
            parse_route_v6(text),
            vec![Gateway {
                interface: "wlan0".into(),
                addr: "fe80::1".parse().unwrap()
            }]
        );
    }

    #[test]
    fn parses_resolv_conf() {
        let text = "# generated\nnameserver 1.1.1.1\nnameserver fe80::1%wlan0 \n\
                    options edns0\nsearch lan example.com\nnameserver bogus\n";
        let (servers, search) = parse_resolv_conf(text);
        assert_eq!(
            servers,
            vec![
                "1.1.1.1".parse::<IpAddr>().unwrap(),
                "fe80::1".parse().unwrap()
            ]
        );
        assert_eq!(search, vec!["lan", "example.com"]);
    }

    #[test]
    fn lists_loopback_last() {
        let list = interfaces();
        let lo = list.iter().find(|i| i.loopback).expect("a loopback");
        assert!(lo.ipv4.contains(&(Ipv4Addr::LOCALHOST, 8)), "{lo:?}");
        assert!(list.last().unwrap().loopback);
    }
}
