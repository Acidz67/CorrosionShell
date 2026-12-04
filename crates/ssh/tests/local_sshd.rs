//! End-to-end test against a throwaway OpenSSH server.
//!
//! Starts `/usr/sbin/sshd` on a random localhost port with its own host key
//! and `authorized_keys`, logging in as the current user. Skipped (with a
//! note on stderr) when `sshd` or `ssh-keygen` is not installed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use corrosion_core::{Error, RemoteFs};
use corrosion_ssh::{
    ConnectOptions, ForwardStats, HostKeyInfo, HostKeyVerifier, KeyLoadError, ShellEvent,
    SshConnection, X11Display, load_private_key, run_local_forward, run_socks_proxy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SSHD: &str = "/usr/sbin/sshd";
const PASSPHRASE: &str = "correct horse";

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

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("-?")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn keygen(path: &Path, passphrase: &str) {
    let ok = Command::new("ssh-keygen")
        .args([
            "-q", "-t", "ed25519", "-N", passphrase, "-C", "cs-test", "-f",
        ])
        .arg(path)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ssh-keygen failed");
}

fn current_user() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn running_as_root() -> bool {
    let out = Command::new("id").arg("-u").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim() == "0"
}

fn start_server() -> Option<Server> {
    if !Path::new(SSHD).exists() || !have("ssh-keygen") {
        eprintln!("skipping: {SSHD} or ssh-keygen not installed");
        return None;
    }
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "cs-sshd-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    keygen(&dir.join("host_key"), "");
    keygen(&dir.join("id_plain"), "");
    keygen(&dir.join("id_locked"), PASSPHRASE);
    let mut authorized = std::fs::read_to_string(dir.join("id_plain.pub")).unwrap();
    authorized += &std::fs::read_to_string(dir.join("id_locked.pub")).unwrap();
    std::fs::write(dir.join("authorized_keys"), authorized).unwrap();

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = format!(
        "Port {port}\n\
         ListenAddress 127.0.0.1\n\
         HostKey {dir}/host_key\n\
         PidFile {dir}/sshd.pid\n\
         AuthorizedKeysFile {dir}/authorized_keys\n\
         PasswordAuthentication no\n\
         KbdInteractiveAuthentication no\n\
         UsePAM no\n\
         StrictModes no\n\
         PermitRootLogin prohibit-password\n\
         Subsystem sftp internal-sftp\n\
         AcceptEnv LANG LC_*\n\
         X11Forwarding yes\n\
         LogLevel ERROR\n",
        dir = dir.display()
    );
    std::fs::write(dir.join("sshd_config"), config).unwrap();
    // Needed when the tests run as root.
    let _ = std::fs::create_dir_all("/run/sshd");

    let child = Command::new(SSHD)
        .args(["-D", "-e", "-f"])
        .arg(dir.join("sshd_config"))
        .spawn()
        .expect("spawn sshd");
    let server = Server { child, port, dir };

    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "sshd did not start listening");
        std::thread::sleep(Duration::from_millis(50));
    }
    Some(server)
}

/// Counts prompts and answers with a fixed choice.
struct Verifier {
    accept: bool,
    asked: AtomicUsize,
}

impl Verifier {
    fn new(accept: bool) -> Arc<Self> {
        Arc::new(Self {
            accept,
            asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl HostKeyVerifier for Verifier {
    async fn confirm_unknown_key(&self, info: &HostKeyInfo) -> bool {
        assert!(info.fingerprint.starts_with("SHA256:"), "{info:?}");
        assert_eq!(info.algorithm, "ssh-ed25519");
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.accept
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn login_shell_and_sftp_against_local_sshd() {
    let Some(server) = start_server() else { return };
    let user = current_user();
    let known_hosts = server.dir.join("known_hosts");
    let mut opts = ConnectOptions::new("127.0.0.1", server.port);
    opts.known_hosts = Some(known_hosts.clone());

    // 1. Unknown host key, user says no: nothing is recorded.
    let no = Verifier::new(false);
    let err = SshConnection::connect(&opts, no.clone())
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::Cancelled), "{err:?}");
    assert_eq!(no.asked.load(Ordering::SeqCst), 1);
    assert!(!known_hosts.exists());

    // 2. User says yes: the key is recorded as [host]:port.
    let yes = Verifier::new(true);
    let mut conn = SshConnection::connect(&opts, yes.clone()).await.unwrap();
    assert_eq!(yes.asked.load(Ordering::SeqCst), 1);
    let recorded = std::fs::read_to_string(&known_hosts).unwrap();
    let entry = format!("[127.0.0.1]:{} ssh-ed25519 ", server.port);
    assert!(recorded.starts_with(&entry), "{recorded}");

    // Passwords are disabled on this server, so it points us at publickey.
    let r = conn.auth_password(&user, "nope").await.unwrap();
    assert!(!r.success());
    assert!(r.allows("publickey"), "{r:?}");

    // Encrypted key: needs a passphrase, rejects a wrong one.
    let locked = server.dir.join("id_locked");
    assert!(matches!(
        load_private_key(&locked, None),
        Err(KeyLoadError::NeedsPassphrase)
    ));
    assert!(matches!(
        load_private_key(&locked, Some("wrong")),
        Err(KeyLoadError::WrongPassphrase)
    ));
    let key = load_private_key(&locked, Some(PASSPHRASE)).unwrap();
    assert!(conn.auth_key(&user, &key).await.unwrap().success());
    assert!(conn.is_authenticated());

    // Shell round trip. A non-root sshd cannot hand out a PTY (it fails to
    // chown it), so this part needs the tests to run as root.
    if running_as_root() {
        let (shell, mut events) = conn.open_shell(80, 24).await.unwrap();
        shell.write(b"echo cs-$((40+2)); exit\n".to_vec());
        let mut output = Vec::new();
        let collect = async {
            while let Some(ev) = events.recv().await {
                match ev {
                    ShellEvent::Data(d) => output.extend_from_slice(&d),
                    ShellEvent::Exit(_) => {}
                    ShellEvent::Closed => break,
                }
            }
        };
        let finished = tokio::time::timeout(Duration::from_secs(10), collect)
            .await
            .is_ok();
        let text = String::from_utf8_lossy(&output);
        assert!(finished, "shell did not exit; output so far: {text}");
        assert!(text.contains("cs-42"), "shell output: {text}");
    } else {
        eprintln!("skipping the PTY shell check: sshd is not running as root");
    }

    // exec on its own channel.
    let out = conn.exec("echo exec-$((6*7))").await.unwrap();
    assert_eq!(out.status, Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "exec-42");

    // The file panel follows the terminal by finding the tagged shell.
    if running_as_root() {
        let tag = "test-tag-1234";
        let (shell, _events) = conn.open_tagged_shell(80, 24, tag).await.unwrap();
        let target = server.dir.display().to_string();
        shell.write(format!("cd '{target}'\n").into_bytes());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let cwd = conn.shell_cwd(tag).await.unwrap();
            if cwd.as_deref() == Some(target.as_str()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shell cwd never became {target}: {cwd:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(conn.shell_cwd("unknown-tag").await.unwrap(), None);
        shell.close();
    }

    // SFTP on the same connection.
    let fs = conn.open_sftp().await.unwrap();
    let home = fs.home_dir().await.unwrap();
    assert!(home.starts_with('/'));
    let path = format!("{}/sftp-roundtrip.txt", server.dir.display());
    fs.write_file(&path, b"hello").await.unwrap();
    assert_eq!(fs.read_file(&path).await.unwrap(), b"hello");
    assert!(fs.is_dir(&server.dir.display().to_string()).await.unwrap());
    assert!(!fs.is_dir(&path).await.unwrap());

    // Streamed transfers, larger than one chunk.
    let big: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
    let local_src = server.dir.join("big-src.bin");
    let local_dst = server.dir.join("big-dst.bin");
    std::fs::write(&local_src, &big).unwrap();
    let remote_big = format!("{}/big-remote.bin", server.dir.display());
    let seen = Arc::new(AtomicUsize::new(0));
    let s2 = seen.clone();
    let progress = move |n: u64| s2.store(n as usize, Ordering::SeqCst);
    assert_eq!(
        fs.upload(&local_src, &remote_big, &progress).await.unwrap(),
        big.len() as u64
    );
    assert_eq!(seen.load(Ordering::SeqCst), big.len());
    assert_eq!(fs.size(&remote_big).await.unwrap(), big.len() as u64);
    fs.download(&remote_big, &local_dst, &|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&local_dst).unwrap(), big);

    // Resume from partway, as the transfer queue does after a pause. The
    // stale tail past the offset must not survive.
    let cut = 345_678usize;
    std::fs::write(&local_dst, [&big[..cut], b"stale tail"].concat()).unwrap();
    assert_eq!(
        fs.download_at(&remote_big, &local_dst, cut as u64, &|_| {})
            .await
            .unwrap(),
        big.len() as u64
    );
    assert_eq!(std::fs::read(&local_dst).unwrap(), big);
    fs.write_file(&remote_big, &big[..cut]).await.unwrap();
    assert_eq!(
        fs.upload_at(&local_src, &remote_big, cut as u64, &progress)
            .await
            .unwrap(),
        big.len() as u64
    );
    assert_eq!(fs.read_file(&remote_big).await.unwrap(), big);
    conn.disconnect().await.unwrap();

    // 3. Known key: connects without asking.
    let quiet = Verifier::new(false);
    let mut conn = SshConnection::connect(&opts, quiet.clone()).await.unwrap();
    assert_eq!(quiet.asked.load(Ordering::SeqCst), 0);
    let plain = load_private_key(&server.dir.join("id_plain"), None).unwrap();
    assert!(conn.auth_key(&user, &plain).await.unwrap().success());
    conn.disconnect().await.unwrap();

    // 4. Changed key: swap in another key for the same host; always rejected.
    let other = server.dir.join("other_host_key");
    keygen(&other, "");
    let other_pub = std::fs::read_to_string(other.with_extension("pub")).unwrap();
    let other_pub: Vec<&str> = other_pub.split_whitespace().take(2).collect();
    std::fs::write(
        &known_hosts,
        format!("[127.0.0.1]:{} {}\n", server.port, other_pub.join(" ")),
    )
    .unwrap();
    let trusting = Verifier::new(true);
    let err = SshConnection::connect(&opts, trusting.clone())
        .await
        .err()
        .unwrap();
    match err {
        Error::HostKeyChanged { line, .. } => assert_eq!(line, 1),
        other => panic!("expected HostKeyChanged, got {other:?}"),
    }
    assert_eq!(trusting.asked.load(Ordering::SeqCst), 0);
    drop(server);
}

/// A local TCP server that answers each connection with `reply` + what it read.
async fn echo_server(reply: &'static str) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                let mut out = reply.as_bytes().to_vec();
                out.extend_from_slice(&buf[..n]);
                let _ = tcp.write_all(&out).await;
            });
        }
    });
    port
}

async fn ask(mut tcp: tokio::net::TcpStream, msg: &[u8]) -> String {
    tcp.write_all(msg).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), tcp.read_to_end(&mut buf))
        .await
        .expect("no answer through the tunnel")
        .unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn jump_host_and_port_forwards() {
    let Some(server) = start_server() else { return };
    let user = current_user();
    let mut opts = ConnectOptions::new("127.0.0.1", server.port);
    opts.known_hosts = Some(server.dir.join("known_hosts"));
    let key = load_private_key(&server.dir.join("id_plain"), None).unwrap();

    // The jump host is the same server: connect through it to itself.
    let mut jump = SshConnection::connect(&opts, Verifier::new(true))
        .await
        .unwrap();
    assert!(jump.auth_key(&user, &key).await.unwrap().success());
    let jump = Arc::new(jump);
    let mut conn = SshConnection::connect_via(&opts, Verifier::new(true), jump.clone())
        .await
        .unwrap();
    assert!(conn.auth_key(&user, &key).await.unwrap().success());
    let out = conn.exec("echo via-$((6*7))").await.unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "via-42");
    let conn = Arc::new(conn);
    let target = echo_server("echo:").await;

    // Local forward.
    let stats = Arc::new(ForwardStats::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_port = listener.local_addr().unwrap().port();
    let fwd = tokio::spawn(run_local_forward(
        conn.clone(),
        listener,
        "127.0.0.1".into(),
        target,
        stats.clone(),
    ));
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", local_port))
        .await
        .unwrap();
    assert_eq!(ask(tcp, b"hi").await, "echo:hi");
    assert_eq!(stats.total(), 1);
    fwd.abort();

    // SOCKS5 with a host name.
    let stats = Arc::new(ForwardStats::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_port = listener.local_addr().unwrap().port();
    let socks = tokio::spawn(run_socks_proxy(conn.clone(), listener, stats.clone()));
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", socks_port))
        .await
        .unwrap();
    tcp.write_all(&[5, 1, 0]).await.unwrap();
    let mut hello = [0u8; 2];
    tcp.read_exact(&mut hello).await.unwrap();
    assert_eq!(hello, [5, 0]);
    let mut req = vec![5, 1, 0, 3, 9];
    req.extend_from_slice(b"localhost");
    req.extend_from_slice(&target.to_be_bytes());
    tcp.write_all(&req).await.unwrap();
    let mut reply = [0u8; 10];
    tcp.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[1], 0, "SOCKS reply {reply:?}");
    assert_eq!(ask(tcp, b"socks").await, "echo:socks");
    socks.abort();

    // Remote forward: the server listens, we connect to the target.
    let stats = Arc::new(ForwardStats::default());
    let bound = conn
        .request_remote_forward("127.0.0.1", 0, "127.0.0.1", target, stats.clone())
        .await
        .unwrap();
    assert_ne!(bound, 0);
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", bound))
        .await
        .unwrap();
    assert_eq!(ask(tcp, b"rev").await, "echo:rev");
    assert_eq!(stats.total(), 1);
    conn.cancel_remote_forward("127.0.0.1", bound)
        .await
        .unwrap();

    // Closing the connection closes the jump host too.
    conn.disconnect().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !jump.is_closed() {
        assert!(Instant::now() < deadline, "jump host still open");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(conn.is_closed());
    drop(server);
}

/// Collect a shell's output until it closes.
async fn shell_output(mut events: tokio::sync::mpsc::UnboundedReceiver<ShellEvent>) -> String {
    let mut output = Vec::new();
    let collect = async {
        while let Some(ev) = events.recv().await {
            match ev {
                ShellEvent::Data(d) => output.extend_from_slice(&d),
                ShellEvent::Exit(_) => {}
                ShellEvent::Closed => break,
            }
        }
    };
    let finished = tokio::time::timeout(Duration::from_secs(20), collect)
        .await
        .is_ok();
    let text = String::from_utf8_lossy(&output).into_owned();
    assert!(finished, "shell did not exit; output so far: {text}");
    text
}

/// A throwaway Xvfb that insists on a cookie.
struct Xvfb {
    child: Child,
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn x11_forwarding_reaches_local_display() {
    if !Path::new("/usr/bin/Xvfb").exists() || !have("xauth") || !have("xdpyinfo") {
        eprintln!("skipping: Xvfb, xauth or xdpyinfo not installed");
        return;
    }
    if !running_as_root() {
        eprintln!("skipping: the X11 check needs a PTY shell, so sshd must run as root");
        return;
    }
    let Some(server) = start_server() else { return };

    // A local X server on a free display number, with its own cookie file.
    let number = (70..200)
        .find(|n| !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists())
        .unwrap();
    let authfile = server.dir.join("Xauthority");
    let ok = Command::new("xauth")
        .arg("-f")
        .arg(&authfile)
        .args([
            "add",
            &format!(":{number}"),
            ".",
            "0123456789abcdef0123456789abcdef",
        ])
        .status()
        .unwrap()
        .success();
    assert!(ok, "xauth add failed");
    let _xvfb = Xvfb {
        child: Command::new("/usr/bin/Xvfb")
            .arg(format!(":{number}"))
            .args(["-nolisten", "tcp", "-auth"])
            .arg(&authfile)
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Xvfb"),
    };
    let socket = format!("/tmp/.X11-unix/X{number}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !Path::new(&socket).exists() {
        assert!(Instant::now() < deadline, "Xvfb did not start");
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut opts = ConnectOptions::new("127.0.0.1", server.port);
    opts.known_hosts = Some(server.dir.join("known_hosts"));
    let mut conn = SshConnection::connect(&opts, Verifier::new(true))
        .await
        .unwrap();
    let key = load_private_key(&server.dir.join("id_plain"), None).unwrap();
    assert!(
        conn.auth_key(&current_user(), &key)
            .await
            .unwrap()
            .success()
    );

    let mut display = X11Display::parse(&format!(":{number}")).unwrap();
    display.xauthority = Some(authfile);
    assert!(
        display.cookie().is_some(),
        "cookie not found in our Xauthority"
    );
    conn.enable_x11_forwarding(display).unwrap();

    let (shell, events) = conn.open_shell(80, 24).await.unwrap();
    assert!(!conn.x11_refused(), "sshd refused X11 forwarding");
    // A program on the server reaches Xvfb with the fake cookie sshd gave
    // it; one without that cookie is turned away by us.
    shell.write(
        b"echo display=$DISPLAY; \
          xdpyinfo >/dev/null && echo x11-$((40+2)); \
          XAUTHORITY=/dev/null xdpyinfo >/dev/null 2>&1 || echo no-cookie-$((40+1)); \
          exit\n"
            .to_vec(),
    );
    let text = shell_output(events).await;
    assert!(text.contains("display=localhost:"), "shell output: {text}");
    assert!(text.contains("x11-42"), "shell output: {text}");
    assert!(text.contains("no-cookie-41"), "shell output: {text}");

    // Turned off: new shells do not ask.
    conn.disable_x11_forwarding();
    let (shell, events) = conn.open_shell(80, 24).await.unwrap();
    shell.write(b"echo display=[${DISPLAY:-none}]; exit\n".to_vec());
    assert!(shell_output(events).await.contains("display=[none]"));
    conn.disconnect().await.unwrap();
    drop(server);
}
