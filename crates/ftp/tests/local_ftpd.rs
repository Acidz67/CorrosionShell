//! End-to-end test against a throwaway FTP server (Python `pyftpdlib`).
//!
//! Skipped, with a note on stderr, when `python3 -m pyftpdlib` is not
//! available (`pip install pyftpdlib`).

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use corrosion_core::{EntryKind, Error, RemoteFs};
use corrosion_ftp::{FtpConfig, FtpFs, FtpSecurity};

struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start() -> Option<Server> {
    let probe = Command::new("python3")
        .args(["-c", "import pyftpdlib"])
        .stderr(Stdio::null())
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        eprintln!("skipping: pyftpdlib is not installed");
        return None;
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = std::env::temp_dir().join(format!("cs-ftpd-{}-{port}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let child = Command::new("python3")
        .args(["-m", "pyftpdlib", "-i", "127.0.0.1", "-w"])
        .args(["-p", &port.to_string()])
        .args(["-d", dir.to_str().unwrap()])
        .args(["-u", "tester", "-P", "secret"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "ftpd did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    Some(Server { child, port, dir })
}

fn config(port: u16, password: &str) -> FtpConfig {
    FtpConfig {
        host: "127.0.0.1".into(),
        port,
        user: "tester".into(),
        password: password.into(),
        security: FtpSecurity::Plain,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn browse_edit_and_transfer() {
    let Some(server) = start() else { return };

    assert!(matches!(
        FtpFs::connect(config(server.port, "wrong")).await,
        Err(Error::AuthFailed)
    ));

    let fs = FtpFs::connect(config(server.port, "secret")).await.unwrap();
    let home = fs.home_dir().await.unwrap();
    assert_eq!(home, "/");

    fs.create_dir("/docs").await.unwrap();
    assert!(fs.is_dir("/docs").await.unwrap());
    fs.write_file("/docs/a.txt", b"hello").await.unwrap();
    assert!(!fs.is_dir("/docs/a.txt").await.unwrap());
    assert_eq!(fs.read_file("/docs/a.txt").await.unwrap(), b"hello");
    assert_eq!(fs.size("/docs/a.txt").await.unwrap(), 5);

    let entries = fs.list_dir("/docs").await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "a.txt");
    assert_eq!(entries[0].kind, EntryKind::File);

    fs.rename("/docs/a.txt", "/docs/b.txt").await.unwrap();

    // Streamed transfers on a second session, as the file browser does.
    let transfers = fs.sibling();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let local_src = server.dir.with_extension("src");
    let local_dst = server.dir.with_extension("dst");
    std::fs::write(&local_src, &big).unwrap();
    let sent = transfers
        .upload(&local_src, "/docs/big.bin", &|_| {})
        .await
        .unwrap();
    assert_eq!(sent, big.len() as u64);
    // Browsing still works on the first session meanwhile.
    assert_eq!(fs.list_dir("/docs").await.unwrap().len(), 2);
    let got = transfers
        .download("/docs/big.bin", &local_dst, &|_| {})
        .await
        .unwrap();
    assert_eq!(got, big.len() as u64);
    assert_eq!(std::fs::read(&local_dst).unwrap(), big);

    // Resume a download and an upload from partway (REST / APPE). The
    // stale tail past the offset must not survive.
    let cut = 1_234_567usize;
    std::fs::write(&local_dst, [&big[..cut], b"stale tail"].concat()).unwrap();
    let first = std::sync::Mutex::new(None);
    let got = transfers
        .download_at("/docs/big.bin", &local_dst, cut as u64, &|n| {
            first.lock().unwrap().get_or_insert(n);
        })
        .await
        .unwrap();
    assert_eq!(got, big.len() as u64);
    assert_eq!(*first.lock().unwrap(), Some(cut as u64));
    assert_eq!(std::fs::read(&local_dst).unwrap(), big);
    fs.write_file("/docs/part.bin", &big[..cut]).await.unwrap();
    let sent = transfers
        .upload_at(&local_src, "/docs/part.bin", cut as u64, &|_| {})
        .await
        .unwrap();
    assert_eq!(sent, big.len() as u64);
    assert_eq!(fs.read_file("/docs/part.bin").await.unwrap(), big);
    fs.remove_file("/docs/part.bin").await.unwrap();

    // A transfer abandoned midway (paused or cancelled) leaves the session
    // usable: the half-used connection is replaced on the next call.
    let started = tokio::sync::Notify::new();
    let on_progress = |_| started.notify_one();
    tokio::select! {
        _ = transfers.download("/docs/big.bin", &local_dst, &on_progress) => {}
        _ = started.notified() => {}
    }
    assert_eq!(transfers.list_dir("/docs").await.unwrap().len(), 2);
    let got = transfers
        .download("/docs/big.bin", &local_dst, &|_| {})
        .await
        .unwrap();
    assert_eq!(got, big.len() as u64);
    assert_eq!(std::fs::read(&local_dst).unwrap(), big);
    let _ = std::fs::remove_file(local_src);
    let _ = std::fs::remove_file(local_dst);

    fs.remove_file("/docs/b.txt").await.unwrap();
    fs.remove_file("/docs/big.bin").await.unwrap();
    fs.remove_dir("/docs").await.unwrap();
    assert!(fs.list_dir("/").await.unwrap().is_empty());
    fs.quit().await;
    // After QUIT the next call logs in again by itself.
    assert!(fs.list_dir("/").await.unwrap().is_empty());
}
