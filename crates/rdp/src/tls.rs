//! TLS for RDP, with trust-on-first-use for server certificates.
//!
//! RDP servers almost always present a self-signed certificate, so the
//! usual CA check would reject nearly every server. Instead, as with SSH
//! host keys, the SHA-256 fingerprint of the certificate is recorded the
//! first time the user accepts it, and a different certificate later is
//! reported as changed. (Windows regenerates its self-signed RDP
//! certificate every few months, so a change is not always an attack;
//! the user decides.)

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use corrosion_core::{Error, Result};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{self, CryptoProvider};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};
use x509_cert::der::Decode;

/// A server certificate the user is asked about.
#[derive(Debug, Clone)]
pub struct CertInfo {
    pub host: String,
    pub port: u16,
    /// `AB:CD:...` SHA-256 fingerprint of the DER certificate.
    pub fingerprint: String,
    /// Subject, e.g. `CN=WIN-SERVER`.
    pub subject: String,
    /// Fingerprint recorded before, when the certificate changed.
    pub previous: Option<String>,
    pub known_certs: PathBuf,
}

/// Asks the user whether to trust a certificate.
#[async_trait]
pub trait CertVerifier: Send + Sync {
    /// `info.previous` is set when a different certificate was trusted
    /// before for this host.
    async fn confirm_cert(&self, info: &CertInfo) -> bool;
}

/// Accepts every certificate during the handshake; the real decision is
/// made afterwards against the known-certificates file. The signature
/// checks still run, so the server must own the key it presents.
#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Upgrade `tcp` to TLS. Returns the stream, the server's DER-encoded
/// public key (needed by CredSSP) and its certificate.
pub(crate) async fn upgrade(
    tcp: TcpStream,
    host: &str,
) -> Result<(TlsStream<TcpStream>, Vec<u8>, CertificateDer<'static>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Protocol(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
        .with_no_client_auth();
    // CredSSP binds to this exact TLS session; resumption breaks it.
    config.resumption = rustls::client::Resumption::disabled();

    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| Error::Connect(format!("invalid host name {host}: {e}")))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Connect(format!("TLS handshake failed: {e}")))?;

    let cert = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .cloned()
        .ok_or_else(|| Error::Protocol("the server sent no TLS certificate".into()))?
        .into_owned();
    let public_key = public_key(&cert)?;
    Ok((tls, public_key, cert))
}

fn public_key(cert: &CertificateDer<'_>) -> Result<Vec<u8>> {
    let parsed = x509_cert::Certificate::from_der(cert.as_ref())
        .map_err(|e| Error::Protocol(format!("unreadable server certificate: {e}")))?;
    Ok(parsed
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .raw_bytes()
        .to_owned())
}

fn subject(cert: &CertificateDer<'_>) -> String {
    x509_cert::Certificate::from_der(cert.as_ref())
        .ok()
        .map(|c| c.tbs_certificate().subject().to_string())
        .unwrap_or_default()
}

pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Serialises updates of the known-certificates file within this process.
static FILE_LOCK: Mutex<()> = Mutex::new(());

fn host_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.to_ascii_lowercase())
}

/// The fingerprint recorded for `host:port`, if any. Format: one
/// `host:port FINGERPRINT` per line.
fn lookup(path: &Path, host: &str, port: u16) -> Option<String> {
    let key = host_key(host, port);
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == key)
        .map(|(_, fp)| fp.trim().to_owned())
}

fn remember(path: &Path, host: &str, port: u16, fp: &str) -> std::io::Result<()> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let key = host_key(host, port);
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = old
        .lines()
        .filter(|l| l.split_once(' ').is_none_or(|(k, _)| k != key))
        .map(str::to_owned)
        .collect();
    lines.push(format!("{key} {fp}"));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    for l in &lines {
        writeln!(f, "{l}")?;
    }
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// Check `cert` against the known-certificates file, asking the user about
/// new or changed certificates.
pub(crate) async fn check(
    cert: &CertificateDer<'_>,
    host: &str,
    port: u16,
    known_certs: &Path,
    verifier: &dyn CertVerifier,
) -> Result<()> {
    let fp = fingerprint(cert.as_ref());
    let previous = lookup(known_certs, host, port);
    if previous.as_deref() == Some(fp.as_str()) {
        return Ok(());
    }
    let info = CertInfo {
        host: host.to_owned(),
        port,
        fingerprint: fp.clone(),
        subject: subject(cert),
        previous,
        known_certs: known_certs.to_owned(),
    };
    if !verifier.confirm_cert(&info).await {
        return Err(Error::HostKeyRejected {
            host: host.to_owned(),
        });
    }
    if let Err(e) = remember(known_certs, host, port, &fp) {
        tracing::warn!("could not save the RDP certificate fingerprint: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_certs_file() {
        let dir = std::env::temp_dir().join(format!("cs-rdp-{}", std::process::id()));
        let path = dir.join("known");
        assert_eq!(lookup(&path, "Host", 3389), None);
        remember(&path, "Host", 3389, "AA:BB").unwrap();
        remember(&path, "other", 3389, "CC").unwrap();
        assert_eq!(lookup(&path, "host", 3389).as_deref(), Some("AA:BB"));
        assert_eq!(lookup(&path, "host", 3390), None);
        remember(&path, "host", 3389, "DD").unwrap();
        assert_eq!(lookup(&path, "host", 3389).as_deref(), Some("DD"));
        assert_eq!(lookup(&path, "other", 3389).as_deref(), Some("CC"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fingerprint_format() {
        assert_eq!(fingerprint(b"").len(), 32 * 3 - 1);
        assert!(fingerprint(b"x").starts_with("2D:71:16"));
    }
}
