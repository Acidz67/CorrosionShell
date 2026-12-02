//! Connect to an RDP server, wait for the desktop, and save it as a PPM.
//!
//! `cargo run -p corrosion-rdp --example rdp_probe -- HOST PORT USER PASSWORD OUT.ppm`
//!
//! Trusts any certificate: for testing against your own servers only.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use corrosion_rdp::{CertInfo, CertVerifier, Input, RdpConfig};

struct TrustAll;

#[async_trait]
impl CertVerifier for TrustAll {
    async fn confirm_cert(&self, info: &CertInfo) -> bool {
        eprintln!("certificate {} ({})", info.fingerprint, info.subject);
        true
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, host, port, user, password, out] = args.as_slice() else {
        eprintln!("usage: rdp_probe HOST PORT USER PASSWORD OUT.ppm");
        std::process::exit(2);
    };
    let cfg = RdpConfig {
        host: host.clone(),
        port: port.parse().unwrap(),
        username: user.clone(),
        password: password.clone(),
        width: 1024,
        height: 768,
        known_certs: std::env::temp_dir().join("rdp_probe_known_certs"),
    };
    let mut session = corrosion_rdp::connect(cfg, Arc::new(TrustAll))
        .await
        .unwrap_or_else(|e| panic!("connect failed: {e}"));
    eprintln!("connected at {}x{}", session.width, session.height);
    session.send(Input::MouseMove { x: 200, y: 200 });
    let mut frames = session.frames.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut count = 0;
    while let Ok(Ok(())) = tokio::time::timeout_at(deadline, frames.changed()).await {
        count += 1;
    }
    eprintln!("{count} frames");
    if let Ok(reason) = session.closed.try_recv() {
        eprintln!("closed: {reason:?}");
    }
    let frame = frames.borrow().clone().expect("no frame received");
    let mut ppm = format!("P6 {} {} 255\n", frame.width, frame.height).into_bytes();
    for px in frame.data.as_chunks::<4>().0 {
        ppm.extend_from_slice(&px[..3]);
    }
    std::fs::write(out, ppm).unwrap();
    session.disconnect();
    tokio::time::sleep(Duration::from_millis(300)).await;
}
