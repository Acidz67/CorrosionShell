# CorrosionShell

An SSH, SFTP, FTP/FTPS and RDP client for Linux, written in Rust with GTK4.
Runs on x86_64 and aarch64.

![SSH session in a tab](docs/img/ssh-session.png)

**Status: SSH terminal works.** You can save servers, log in over SSH in
tabs with a password, a private key (encrypted or not), ssh-agent or
keyboard-interactive / 2FA, and reconnect a dropped session. Each SSH tab
has a remote file panel on the left (SFTP over the same login) that follows
the terminal's folder; see below. Standalone SFTP/FTP tabs are not wired up
yet; RDP is a stub. See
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
  right-click menu. Transfers stream with a progress bar and can be
  cancelled.
* Keys: Ctrl+Shift+E show/hide the panel (or the folder button in the header
  bar), Backspace parent folder, F2 rename, Delete delete, F5 refresh,
  Ctrl+H hidden files. Drag the divider to resize it.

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
  * **Search** (**Ctrl+Shift+K**, or just start typing in the list) filters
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
| `crates/app` | The GTK4 application |
