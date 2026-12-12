# CorrosionShell

An SSH, SFTP, FTP/FTPS and RDP client for Linux, written in Rust with GTK4.
Runs on x86_64 and aarch64.

![Scaffold screenshot](docs/img/scaffold.png)

**Status: early scaffold.** The window, tabs, saved-sessions sidebar, local
terminal and editor widgets run. SSH shell, SFTP and FTP backends compile
and are being wired into the UI; RDP is a stub. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design and milestones.

## Planned features

* SSH terminal with key auth (ed25519, ECDSA, RSA, encrypted keys, ssh-agent)
* Saved sessions for many servers, credentials in the system keyring
* Tabs for concurrent sessions
* Remote file browser for SFTP and FTP/FTPS, with drag and drop transfers
* Syntax-highlighted editor that saves straight back to the server
* RDP remote desktop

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

Saved sessions live in `~/.config/corrosionshell/sessions.toml`. Until the
connection dialog lands you can add one by hand:

```toml
[[session]]
id = "8b7c3e5e-2f0b-4b8e-9d4a-0d1f8f2b9a11"
name = "Prod web"
protocol = "ssh"          # ssh | sftp | ftp | ftps | rdp
host = "web01.example.com"
port = 22
username = "deploy"
auth = { kind = "public_key", key_path = "/home/me/.ssh/id_ed25519" }
```

The host must already be in `~/.ssh/known_hosts` (connect once with `ssh`).

## Layout

| Crate | Purpose |
|---|---|
| `crates/core` | Session profiles, `RemoteFs` trait, errors |
| `crates/store` | Saved sessions (TOML) and secrets (Secret Service) |
| `crates/ssh` | SSH shell + SFTP (russh) |
| `crates/ftp` | FTP / FTPS (suppaftp) |
| `crates/rdp` | RDP (IronRDP) |
| `crates/app` | The GTK4 application |
