//! Name lookups.

use std::ffi::CStr;
use std::io;
use std::net::{IpAddr, SocketAddr};

use crate::clean_host;

/// Resolve `host` (a name or an address) to its addresses, IPv4 first.
pub async fn resolve(host: &str) -> io::Result<Vec<IpAddr>> {
    let host = clean_host(host);
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no host given"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    let mut ips: Vec<IpAddr> = Vec::new();
    for sa in tokio::net::lookup_host((host, 0)).await? {
        if !ips.contains(&sa.ip()) {
            ips.push(sa.ip());
        }
    }
    // Stable sort: keeps the resolver's order within each family.
    ips.sort_by_key(|ip| ip.is_ipv6());
    if ips.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{host} has no addresses"),
        ));
    }
    Ok(ips)
}

/// Look up the name of `ip` (reverse DNS). `Ok(None)` when it has none.
pub async fn reverse(ip: IpAddr) -> io::Result<Option<String>> {
    tokio::task::spawn_blocking(move || reverse_blocking(ip))
        .await
        .map_err(io::Error::other)?
}

fn reverse_blocking(ip: IpAddr) -> io::Result<Option<String>> {
    let sa: socket2::SockAddr = SocketAddr::new(ip, 0).into();
    let mut host = [0 as libc::c_char; libc::NI_MAXHOST as usize];
    // SAFETY: `sa` is a valid socket address of `sa.len()` bytes and `host`
    // is a writable buffer of the length passed; no service buffer is used.
    let rc = unsafe {
        libc::getnameinfo(
            sa.as_ptr().cast(),
            sa.len(),
            host.as_mut_ptr(),
            host.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    match rc {
        0 => {
            // SAFETY: getnameinfo wrote a NUL-terminated string into `host`.
            let name = unsafe { CStr::from_ptr(host.as_ptr()) };
            Ok(Some(name.to_string_lossy().into_owned()))
        }
        libc::EAI_NONAME => Ok(None),
        libc::EAI_AGAIN => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the DNS server did not answer",
        )),
        libc::EAI_SYSTEM => Err(io::Error::last_os_error()),
        code => {
            // SAFETY: gai_strerror returns a static NUL-terminated string.
            let msg = unsafe { CStr::from_ptr(libc::gai_strerror(code)) };
            Err(io::Error::other(msg.to_string_lossy().into_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_literals_and_localhost() {
        assert_eq!(
            resolve("[::1]").await.unwrap(),
            vec!["::1".parse::<IpAddr>().unwrap()]
        );
        let ips = resolve("localhost").await.unwrap();
        assert!(ips.iter().all(|ip| ip.is_loopback()), "{ips:?}");
        assert!(resolve("  ").await.is_err());
    }

    #[tokio::test]
    async fn reverse_lookup_of_loopback() {
        // /etc/hosts maps 127.0.0.1 to localhost on any sane system.
        let name = reverse("127.0.0.1".parse().unwrap()).await.unwrap();
        assert!(name.is_some());
    }
}
