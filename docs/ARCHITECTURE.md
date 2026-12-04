# CorrosionShell architecture

CorrosionShell is a Linux desktop client for **SSH, SFTP, FTP/FTPS and RDP**,
written in Rust, targeting **x86_64 and aarch64**.

Required features, and where each lives:

| Feature | Where |
|---|---|
| SSH terminal with key auth (ed25519, ECDSA, RSA, passphrases) | `corrosion-ssh` + VTE widget in `corrosionshell` |
| Saved sessions for many servers, grouped in folders | `corrosion-core::SessionProfile`, `corrosion-store::ProfileStore` |
| Secure credential storage | `corrosion-store::SecretStore` (Secret Service via `oo7`) |
| Tabs for concurrent sessions | `adw::TabView` in `corrosionshell` |
| Remote file browser for SSH/SFTP and FTP/FTPS | `corrosion-core::RemoteFs`, implemented by `SftpFs` and `FtpFs` |
| Syntax-highlighted text editor (edit remote files in place) | GtkSourceView 5 in `corrosionshell::editor` |
| RDP | `corrosion-rdp` (IronRDP) |

## 1. GUI toolkit: GTK4 + libadwaita

**Decision:** GTK4 via `gtk4-rs`, with `libadwaita`, **VTE** (terminal) and
**GtkSourceView 5** (editor).

Why: the two hardest widgets in this app are a correct terminal emulator and
a real code editor. GTK is the only toolkit where both already exist as
mature, maintained widgets with Rust bindings:

* **VTE** is the terminal used by GNOME Terminal, Ptyxis, Tilix and Remmina.
  It handles xterm-256color, true colour, Unicode/wide chars, mouse
  reporting, selection, search, hyperlinks and scrollback. We do not spawn
  a local process for SSH tabs: bytes from the SSH channel go into
  `Terminal::feed`, and keystrokes come back through the `commit` signal.
* **GtkSourceView 5** gives syntax highlighting for ~150 languages, line
  numbers, search/replace, auto-indent, bracket matching, light/dark
  schemes, and undo.
* **libadwaita** gives `TabView`/`TabBar` (drag-reorder, detach to new
  window, pinning), the split-view sidebar, toasts and dialogs, and it
  follows the system dark mode.

Alternatives considered:

| Toolkit | Verdict |
|---|---|
| egui / eframe | Fast to prototype, but we would need to write the terminal (`alacritty_terminal` + custom renderer) and the editor ourselves. Large risk for "full feature rich". |
| iced | Same gap: `iced_term` is young and there is no editor of GtkSourceView's calibre. |
| Slint | Good for forms, no terminal or code editor widgets. |
| Tauri (web UI) | Possible with xterm.js + Monaco, but it adds a WebView and a JS stack, which defeats the "Rust client" goal. |

Cost of the choice: GTK, VTE and GtkSourceView are C libraries, so builds
need the `-dev` packages (see README) and we compile natively on each
architecture rather than cross-compiling. Ubuntu 24.04 / Debian 13 are the
baseline: GTK 4.14, libadwaita 1.5, VTE 0.76, GtkSourceView 5.12. The crate
feature flags in `Cargo.toml` (`v4_14`, `v1_5`, `v0_76`, `v5_12`) pin us to
those, so the binary runs on any distro at least that new.

## 2. Protocol crates

| Protocol | Crate | Notes |
|---|---|---|
| SSH | [`russh`](https://crates.io/crates/russh) 0.65 | Pure Rust, async (tokio). Built with the `ring` backend (no cmake/C toolchain for crypto, builds cleanly on aarch64). Supports OpenSSH key formats, encrypted keys, ssh-agent, keyboard-interactive, `known_hosts`. |
| SFTP | [`russh-sftp`](https://crates.io/crates/russh-sftp) 4 | Runs over a russh channel, so a terminal tab and its file browser share **one** login. |
| FTP / FTPS | [`suppaftp`](https://crates.io/crates/suppaftp) 13 | Async tokio API, explicit TLS via rustls (`ring`) with the distro CA store (`rustls-native-certs`). MLSD with LIST fallback. |
| RDP | [`ironrdp-*`](https://github.com/Devolutions/IronRDP) | Pure Rust, used in production by Devolutions. We depend on the individual crates (`ironrdp-connector` 0.12, `-session`, `-graphics`, `-input`, `-tokio`), not the `ironrdp` meta crate, because the meta crate lags behind and pins RustCrypto pre-releases that conflict with russh. |
| Secrets | [`oo7`](https://crates.io/crates/oo7) 0.7 | Pure Rust Secret Service client (GNOME Keyring, KWallet). Inside Flatpak it switches to the sandboxed encrypted-file keyring automatically. |

FreeRDP via FFI was considered for RDP. It is more complete today (RemoteFX,
H.264/AVC444, smart cards), but it is a large C dependency with its own
event loop. IronRDP keeps the build pure-Rust-plus-GTK and fits the tokio
model. If a codec gap appears, an out-of-process FreeRDP helper is the
fallback.

## 3. Workspace layout

```
crates/
  core/   corrosion-core   Domain model. No I/O, no GUI.
                           SessionProfile, Protocol, AuthMethod,
                           RemoteFs trait, DirEntry, Error.
  store/  corrosion-store  ProfileStore (TOML) + SecretStore (keyring).
  ssh/    corrosion-ssh    SshConnection, ShellChannel, SftpFs (RemoteFs).
  ftp/    corrosion-ftp    FtpFs (RemoteFs), plain or explicit TLS.
  rdp/    corrosion-rdp    connect() -> RdpSession: TLS + NLA, frames, input.
  nettools/ corrosion-nettools  Ping (ICMP ping sockets, TCP fallback),
                           TCP connect port scan, DNS, local network info.
  app/    corrosionshell   GTK4 binary: window, tabs, sidebar,
                           terminal, editor, file browser.
```

Dependency direction is strictly `app -> {store, ssh, ftp, rdp} -> core`
(`nettools` stands alone: it needs no session model).
Protocol crates never depend on GTK, so they can be tested headless and
reused by a future CLI.

## 4. Threading model

* GTK owns the main thread. Widgets are only touched there.
* One shared multi-threaded **tokio runtime** (`corrosionshell::runtime()`)
  runs all network I/O.
* Work goes UI -> tokio with `runtime().spawn(...)`. Results come back
  over `async-channel`, awaited on the GTK main loop with
  `glib::spawn_future_local`. No blocking calls on the main thread, ever.
* Each SSH shell is driven by one tokio task (`corrosion-ssh::shell`)
  that owns the channel and multiplexes input, resize and output via
  `tokio::select!`.
* FTP has a single control connection, so `FtpFs` serialises commands with
  a mutex. Long transfers will use a second `FtpFs` so browsing stays
  responsive.

## 5. Sessions and credentials

* Profiles are stored in `$XDG_CONFIG_HOME/corrosionshell/sessions.toml`
  (written atomically). They hold **no secrets**: host, port, user,
  protocol, auth method, key path, folder.
* Passwords and key passphrases go into the Secret Service, keyed by
  `{application, profile id, kind}`. Deleting a profile deletes its secrets.
* Private keys stay where they are on disk (`~/.ssh/...`); we store the path
  only. ssh-agent is supported so keys never need to be read by us at all.
* Host keys are checked against `~/.ssh/known_hosts` (shared with OpenSSH).
  Unknown keys prompt with the SHA256 fingerprint and are appended in
  OpenSSH format once accepted; changed keys are always rejected with a
  clear warning and the `ssh-keygen -R` command to clear the old entry.

### Login flow

`corrosion-ssh` splits a login in two so a wrong password can be retried
on the same TCP connection: `SshConnection::connect` (key exchange plus
host key check through a `HostKeyVerifier`), then `auth_password`,
`auth_key`, `auth_agent`, `auth_keyboard_interactive` or `auth_none`, each
returning an `AuthOutcome` with the methods the server still accepts.

The app's `login` module runs that sequence on tokio. For a password or
key passphrase it tries, in order: what was typed in the connection
dialog, the keyring, then a prompt (three tries). Secrets typed at a prompt
are stored only after they worked and only if "Remember" is ticked. If the
profile's method is rejected, it falls back to keyboard-interactive and
then password when the server offers them, which also covers servers that
want a second factor after a key.

Prompts are shown by a `Prompter`: the tokio side sends a request over a
channel to a future on the GTK main loop, which shows an `AdwAlertDialog`
and answers over a oneshot channel. If the tab is closed mid-login, the
login task is aborted and the connection dropped.
* Never log secrets: `Credentials` has a redacting `Debug` impl.

## 6. UI structure

```
AdwApplicationWindow
└── AdwOverlaySplitView
    ├── sidebar: saved-sessions tree (nested folders, search + quick
    │   connect, context menus, drag and drop; tree logic in
    │   core::session_tree, folders persisted by store::ProfileStore)
    └── content: AdwToolbarView
        ├── header bar (new tab menu, connect, settings)
        ├── AdwTabBar
        └── AdwTabView
            ├── SSH tab:  GtkPaned [ SFTP file panel | VTE terminal ]
            ├── SFTP/FTP tab: file browser
            ├── Transfer tab: [ local files | ⇄ | remote FilePanel ] on the session's connection
            ├── Editor tab: GtkSourceView (save = upload)
            ├── RDP tab: framebuffer widget (GdkMemoryTexture)
            └── Network tools tab: AdwViewStack [ ping | port scan | DNS | info ]
```

Network tools (`app/src/nettools_tab.rs` on `corrosion-nettools`): ping
uses Linux ping sockets (`SOCK_DGRAM` + `IPPROTO_ICMP`), which need no root
when the user's group is in `net.ipv4.ping_group_range` (the default on
current desktop distributions); otherwise it times TCP handshakes. The port
scanner does full TCP connects, 128 at a time, so it needs no privileges
either. Interface data comes from `getifaddrs` and `/sys/class/net`,
gateways from `/proc/net/route` and `ipv6_route`, DNS servers from
`resolv.conf` (following systemd-resolved to its upstream list).

SSH file panel (`app/src/file_panel.rs`, done): a `GtkListView` over a
`gio::ListStore`, beside the terminal in a `GtkPaned`. It follows the
shell's working directory in two ways: from OSC 7 when the remote shell
emits it (VTE parses it), otherwise by asking the server after each Enter.
For the latter the shell channel is opened with
`LC_CORROSIONSHELL_TAB=<uuid>` in its environment (`LC_*` passes the
default `AcceptEnv`), and an exec channel runs a small `sh` script that
finds processes carrying that tag in `/proc`, picks the terminal's
foreground process group and prints its `cwd`. If that never works on a
server (not Linux, or `AcceptEnv` refused), the tab stops asking.

Standalone file browser (planned): `GtkColumnView` over a `gio::ListStore` of entries (name,
size, modified, permissions), breadcrumb path bar, drag and drop to and from
the desktop, upload/download queue with progress, rename, delete, mkdir,
chmod. Double-clicking a text file opens it in an editor tab; Ctrl+S writes
it back through `RemoteFs::write_file`.

RDP: the session loop decodes updates into an IronRDP `DecodedImage` and
publishes a copy at most every 33 ms through a `tokio::sync::watch`
channel; the tab shows it as a `GdkMemoryTexture` in a `GtkPicture` scaled
to fit. Keys are sent as scan codes (XKB key code - 8 = evdev, mapped to
set 1), so the server's own layout applies; pointer and wheel events go
through `ironrdp-input`. The desktop size is taken from the tab when
connecting. Server certificates are trusted on first use and recorded in
`~/.config/corrosionshell/rdp_known_certs`; a changed certificate asks
again with a warning. Security: NLA (CredSSP, NTLM) is preferred, TLS-only
is allowed for xrdp and older servers.

## 7. Builds, CI and packaging

* CI (`.github/workflows/ci.yml`) builds natively on GitHub's
  `ubuntu-24.04` (x86_64) and `ubuntu-24.04-arm` (aarch64) runners: fmt,
  clippy with `-D warnings`, tests, and a release build uploaded as an
  artifact per architecture. Native ARM runners avoid cross-compiling GTK.
* Packaging plan: **Flatpak** first (GNOME runtime ships GTK, VTE,
  GtkSourceView; covers every distro and both arches), then `.deb` via
  `cargo-deb`, then AppImage.
* MSRV is Rust 1.95, driven by `oo7` and IronRDP.

## 8. Milestones

1. **SSH terminal (usable daily).** Done: connection dialog
   (new/edit/duplicate/delete profile, folders), password and key
   passphrase prompts with "remember in keyring", unknown-host-key prompt
   and changed-key refusal, ssh-agent and keyboard-interactive auth with
   OpenSSH-style fallback, copy/paste, reconnect banner. Still to do:
   terminal settings (font, palette, scrollback), find in terminal.
2. **File browser.** Done: SFTP side panel in SSH tabs that follows the
   terminal's folder, streamed upload/download (drag and drop in), rename,
   delete, mkdir, open-in-editor with save-back, and standalone SFTP and
   FTP/FTPS tabs, and a transfer queue per panel (`transfer_queue.rs`):
   one entry per file, pause/resume from the byte reached
   (`RemoteFs::download_at`/`upload_at`), retry, cancel, overall speed and
   time left, waiting through reconnects. Still to do: chmod UI, drag out
   to the desktop, FTPS certificate trust prompt.
3. **RDP.** Done: IronRDP connection loop with NLA, certificate
   trust-on-first-use, framebuffer widget, mouse and keyboard,
   Ctrl+Alt+Del, reconnect. Still to do: clipboard, live resize (Display
   Control channel), Kerberos, audio, drive redirection.
4. **Polish.** Done: jump hosts (`SessionProfile::jump_host`, a chain of
   saved sessions; `SshConnection::connect_via` runs the next handshake over
   a `direct-tcpip` channel) and saved SSH tunnels (`corrosion_core::Tunnel`;
   local, remote and SOCKS4/5 forwards in `corrosion-ssh::forward`, managed
   by `corrosionshell::tunnels`, one connection per running tunnel), and X11
   forwarding (`SessionProfile::x11_forwarding`; `corrosion-ssh::x11` hands
   the server a fake MIT cookie and swaps in the local display's real one
   on each `x11` channel, `ssh -Y` style). Split terminals and multi-exec
   (`app/src/panes.rs`). Still to do: import from `~/.ssh/config`, session
   search, Flatpak release.

## 9. Known risks

* **RustCrypto pre-release churn.** russh, IronRDP and friends depend on
  pre-release versions of RustCrypto crates. Only some version combinations
  resolve; `Cargo.lock` is committed and upgrades should be done as a
  group, checked with `cargo update` + full build.
* **VTE feed model.** Feeding remote bytes into VTE is well-trodden
  (Remmina does it), but VTE has no grid-resize signal; we poll the grid
  size on the frame clock and send `window-change` when it changes.
* **RDP codec coverage.** IronRDP supports RemoteFX and bitmap codecs; H.264
  (AVC444) support is newer. Fall back to FreeRDP out of process if needed.
