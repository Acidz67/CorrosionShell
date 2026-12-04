# CorrosionShell

An SSH, SFTP, FTP/FTPS and RDP client for Linux, written in Rust with GTK4.
Runs on x86_64 and aarch64.

![SSH session in a tab](docs/img/ssh-session.png)

**Status: SSH terminal works.** You can save servers, log in over SSH in
tabs with a password, a private key (encrypted or not), ssh-agent or
keyboard-interactive / 2FA, and reconnect a dropped session. Each SSH tab
has a remote file panel on the left (SFTP over the same login) that follows
the terminal's folder; see below. SFTP and FTP/FTPS sessions open as
full-tab file browsers, and RDP sessions show the remote desktop (NLA or
TLS, scaled to the tab, with mouse and keyboard). See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design and milestones.

## Remote file panel in SSH tabs

![File panel beside an SSH terminal](docs/img/ssh-file-panel.png)

* Opens over SFTP on the tab's own connection: no second login.
* **Follows the terminal**: `cd` in the shell and the panel moves with you.
  Toggle with the target button. Works on Linux servers that accept `LC_*`
  variables (the OpenSSH default on Fedora, Debian, Ubuntu); shells that
  report their folder (OSC 7) are followed on any server.
* Double-click a folder to open it, a text file to edit it in a tab (Ctrl+S
  uploads it back).
* Upload with the toolbar button or by dragging files and folders from your
  file manager onto the panel. Download, rename, delete (folders
  recursively), new folder, copy path, "Open terminal here" from the
  right-click menu. Uploads and downloads go into a transfer queue (below).
* Keys: Ctrl+Shift+E show/hide the panel (or the folder button in the header
  bar), Backspace parent folder, F2 rename, Delete delete, F5 refresh,
  Ctrl+H hidden files. Drag the divider to resize it.

## Side-by-side transfer tab

![Transfer tab: this computer on the left, the server on the right](docs/img/transfer-tab.png)

For moving files between your PC and a server, open a transfer tab from any
SSH, SFTP or FTP tab: the split-view button in the header bar, or the same
button in the file panel's toolbar.

* **Left** is this computer, **right** is the server (starting in the folder
  the session tab was showing). It reuses the session's connection, so there
  is no second login.
* Drag files and folders from one side to the other, or select them and use
  the arrow buttons in the middle (→ upload, ← download). Right-click on the
  left side for Upload, Open, Rename, Move to Trash and Copy path.
* The left side watches its folder, so downloads appear as they finish.
* If the session disconnects, the transfer tab waits and picks the
  connection up again when you reconnect.

## Transfer queue

![Transfer queue: one row per file with progress, speed and time left](docs/img/transfer-queue.png)

Every upload and download, from a transfer tab or a file panel, joins that
panel's queue. Keep adding files while others copy; folders are expanded
into one row per file.

* The strip at the bottom shows the overall progress, speed and time left.
  Its buttons pause or resume everything, retry failed files, open the
  queue, and cancel everything.
* In the queue, each file has its own progress bar, speed and time left,
  and can be paused, resumed, retried or cancelled on its own.
* Pausing stops a file where it is. Resuming and retrying carry on from that
  byte instead of starting over (SFTP seeks, FTP uses `REST` and `APPE`).
* SFTP copies up to three files at once on the session's connection; FTP
  copies one at a time on its own login, so browsing stays quick.
* If the connection drops, running files wait and carry on by themselves
  once the session reconnects. Cancelling a file deletes the part copied so
  far.

## Network tools

![Network tools tab: a port scan of a local server](docs/img/network-tools.png)

Open it from the new tab menu (**Network tools**) or with Ctrl+Shift+K.
When a session tab is selected, its server is filled in already.

* **Ping**: ICMP echo with round-trip times, loss and min/avg/max. Set a
  count (0 runs until you press Stop) and an interval. Where the system does
  not allow unprivileged ICMP, it times TCP connections instead (to the
  session's port, or 443); type `host:port` to always ping a TCP port.
* **Port scan**: checks a list of TCP ports (common ports, 1–1024, all, or
  your own such as `22, 80, 8000-8100`) and lists the open ones with their
  usual service. Closed and filtered ports are counted.
* **DNS lookup**: a name's IPv4 and IPv6 addresses and their reverse names.
* **Network info**: host name, default gateways, DNS servers and every
  interface with its addresses, MAC, MTU and link speed.

## Planned features

* SSH terminal with key auth (ed25519, ECDSA, RSA, encrypted keys, ssh-agent)
* Saved sessions for many servers, credentials in the system keyring
* Tabs for concurrent sessions
* Remote file browser for SFTP and FTP/FTPS, with drag and drop transfers
* Syntax-highlighted editor that saves straight back to the server
* RDP remote desktop

## Building

Needs Rust 1.95+ and the GTK development packages.

Debian / Ubuntu 24.04+:

```sh
sudo apt install build-essential pkg-config \
  libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev libgtksourceview-5-dev
```

Fedora 40+:

```sh
sudo dnf install gcc pkgconf-pkg-config \
  gtk4-devel libadwaita-devel vte291-gtk4-devel gtksourceview5-devel
```

Arch:

```sh
sudo pacman -S base-devel gtk4 libadwaita vte4 gtksourceview5
```

Then:

```sh
cargo run -p corrosionshell
```

## Using it

* **New connection:** the **+** button in the sidebar, or **Ctrl+N**. Fill in
  host, username and the login method, then **Connect** (saves and opens a
  tab) or **Save**. Leave the folder empty or type e.g. `Work/Prod` to group
  sessions in the sidebar.
* **Connect to a saved session:** click it in the sidebar. The **⋮** menu on
  each row has Edit, Duplicate and Delete.
* **Passwords and key passphrases** are asked for when needed. Tick
  *Remember in keyring* to store them in GNOME Keyring / KWallet (Secret
  Service); they are never written to the sessions file.
* **Host keys** are checked against `~/.ssh/known_hosts`, shared with
  OpenSSH. A server you have not seen before shows its fingerprint and asks
  before trusting it. A *changed* key is always refused, with the
  `ssh-keygen -R` command to run if the change is expected.
* **Copy / paste** in terminals: Ctrl+Shift+C / Ctrl+Shift+V.
* When a session ends, a banner offers **Reconnect** in the same tab.

![Unknown host key prompt](docs/img/host-key.png)

Saved sessions live in `~/.config/corrosionshell/sessions.toml` (no
secrets in it), so you can also edit or back it up by hand.

## Layout

| Crate | Purpose |
|---|---|
| `crates/core` | Session profiles, `RemoteFs` trait, errors |
| `crates/store` | Saved sessions (TOML) and secrets (Secret Service) |
| `crates/ssh` | SSH shell + SFTP (russh) |
| `crates/ftp` | FTP / FTPS (suppaftp) |
| `crates/rdp` | RDP (IronRDP) |
| `crates/nettools` | Ping, port scan, DNS lookup, network info |
| `crates/app` | The GTK4 application |
