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

## SSH tunnels and jump hosts

![SSH tunnel manager](docs/img/ssh-tunnels.png)

**Jump hosts.** In a session's settings, pick another saved SSH session as
its *Jump host* (like OpenSSH `ProxyJump`). CorrosionShell logs in to the
jump host first, then reaches the server through it; the jump host can have
its own jump host, so chains work too. Each hop uses its own saved login
method and keyring secrets, and host keys are checked end to end. Works for
SSH and SFTP sessions, and for tunnels.

**Tunnels.** The ⇄ button in the header bar opens the tunnel manager. Each
tunnel runs over a saved SSH session (and its jump hosts):

| Type | Same as | Use it to |
|---|---|---|
| Local forward | `ssh -L` | Reach something only the server can see, e.g. a database: `127.0.0.1:15432 → db.internal:5432` |
| Remote forward | `ssh -R` | Publish a port of this computer on the server, e.g. a dev server: server `127.0.0.1:8080 → localhost:3000` |
| Dynamic (SOCKS) | `ssh -D` | Run a SOCKS4/4a/5 proxy here; point a browser at it to browse from the server's network |

* Start and stop with the switch; the row shows open and total connections
  and bytes moved. Tunnels are saved, and *Start when CorrosionShell opens*
  brings them up on launch.
* Each running tunnel keeps its own connection. If it drops, the row turns
  red with the reason; flip the switch to start it again.
* Tip: for RDP to a machine behind SSH, add a local forward to its port
  3389 and point an RDP session at `127.0.0.1` and the local port.

## X11 forwarding

Turn on *X11 forwarding* in an SSH session's settings, and graphical
programs you start in its terminal (`xclock`, `gedit`, `virt-manager`…) open
as windows on your desktop, like `ssh -Y`.

* On Wayland they go to XWayland, which GNOME, KDE and most other
  compositors provide; on X11 to your X server. CorrosionShell uses
  `$DISPLAY`, or the first X server it finds if that is not set.
* The server only ever gets a random cookie. CorrosionShell checks it on
  every incoming window and swaps in your display's real cookie (from
  `$XAUTHORITY` or `~/.Xauthority`) locally.
* The server needs `X11Forwarding yes` in `sshd_config` and `xauth`
  installed. If it refuses, the terminal says so and the shell opens anyway.

## Split panes and multi-exec

![Two SSH panes in one tab with multi-exec on](docs/img/split-panes.png)

Terminal tabs (SSH and local) can hold several terminals side by side, like
MobaXterm's split view and multi-execution mode. Use the grid button in the
header bar, the buttons on each pane's title bar, or the keyboard:

* **Ctrl+Shift+D** split right, **Ctrl+Shift+O** split down. The new pane
  opens the same session again (a new login to the same server, or another
  local shell). Split SSH panes start without the file panel; Ctrl+Shift+E
  shows it.
* **Alt+arrow keys** move between panes, **Ctrl+Shift+W** closes the
  focused pane (the last one closes the tab). Drag a divider to resize.
* **Ctrl+Shift+I** turns multi-exec on: what you type or paste in one pane
  is typed into every other pane of the tab too. Tick *Multi-exec reaches
  every tab* in the grid menu to reach all terminal tabs instead. Panes
  that receive input have a red title bar; click the keyboard button on a
  pane's title bar to leave it out.

## Planned features

* SSH terminal with key auth (ed25519, ECDSA, RSA, encrypted keys, ssh-agent)
* Saved sessions for many servers, credentials in the system keyring
* Tabs for concurrent sessions
* Remote file browser for SFTP and FTP/FTPS, with drag and drop transfers
* Syntax-highlighted editor that saves straight back to the server
* RDP remote desktop
* SSH tunnels (local, remote, SOCKS) and jump hosts
* X11 forwarding for remote graphical programs

## Install

One line, on x86_64 or ARM (aarch64):

```sh
curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh
```

It installs the latest release with your package manager: the `.rpm` with
dnf on Fedora (or zypper on openSUSE), the `.deb` with apt on Debian and
Ubuntu, and the AppImage in `~/.local/bin` everywhere else (including Fedora
Silverblue and other image-based systems). Downloads are checked against the
release's `SHA256SUMS`. Run the same line again to upgrade. Options go after
`sh -s --`:

```sh
curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh -s -- --appimage   # force the AppImage
curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh -s -- --version v0.1.0
curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh -s -- --uninstall
```

### Manual install

Packages are also on the
[Releases page](https://github.com/acidz67/corrosionshell/releases). Pick the
file for your distro and machine (`x86_64`/`amd64` for Intel and AMD,
`aarch64`/`arm64` for ARM):

* **Fedora 40+ / openSUSE:** `sudo dnf install ./corrosionshell-<version>-1.x86_64.rpm`
  (dnf also takes the download URL directly)
* **Debian 13+ / Ubuntu 24.04+:** `sudo apt install ./corrosionshell_<version>-1_amd64.deb`
* **Anything else:** `chmod +x CorrosionShell-<version>-x86_64.AppImage` and run it.
  It bundles GTK and needs glibc 2.39 or newer.

CorrosionShell then appears in your applications menu. See
[packaging/README.md](packaging/README.md) for how packages and releases are
made.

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
* **Session sidebar** (MobaXterm-style tree):
  * **Double-click** a session (or select it and press **Enter**) to
    connect. Double-click a folder, or click its arrow, to open or close
    it; open/closed state is remembered.
  * **Right-click** a session for Connect, Edit, Duplicate (copies the
    stored password too), Copy Address, Move To and Delete. Right-click a
    folder for Connect All, New Session Here, New Subfolder, Rename, Move
    To, Expand/Collapse All and Delete Folder. Right-click empty space for
    New Session / New Folder.
  * **Drag** sessions or folders onto a folder to move them, or onto empty
    space to move them to the top level.
  * **Search** (**Ctrl+Shift+F**, or just start typing in the list) filters
    by name, host, user, folder and protocol. **Enter** opens the first
    match.
  * **Quick connect:** type `user@host`, `host:2222` or
    `rdp://admin@10.0.0.5` in the search box and press Enter to connect
    without saving. A *Save…* button then offers to keep it.
  * Keys: **F2** edits a session or renames a folder, **Delete** deletes,
    **Left/Right** close/open folders, **Menu** or **Shift+F10** opens the
    context menu. **Ctrl+Shift+B** shows or hides the sidebar.

  ![Session sidebar](docs/img/session-sidebar.png)
* **Passwords and key passphrases** are asked for when needed. Tick
  *Remember in keyring* to store them in GNOME Keyring / KWallet (Secret
  Service); they are never written to the sessions file.
* **Host keys** are checked against `~/.ssh/known_hosts`, shared with
  OpenSSH. A server you have not seen before shows its fingerprint and asks
  before trusting it. A *changed* key is always refused, with the
  `ssh-keygen -R` command to run if the change is expected.
* **Copy / paste** in terminals: Ctrl+Shift+C / Ctrl+Shift+V.
* **Right-click** a terminal (or press Menu / Shift+F10) for copy, paste,
  select all, find, zoom, reset, the file panel and transfer tab (SSH), and
  split/close pane. **Find** searches the scrollback: Enter or Ctrl+Shift+G
  goes up, Shift+Enter or Ctrl+G goes down, Escape closes it. It ignores
  case unless the text has capitals. Apps that use the mouse (vim, htop)
  get right-clicks themselves; hold Shift to open the menu there.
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
