#!/bin/sh
# CorrosionShell installer.
#
#   curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh
#
# Picks the right package for this machine from the latest GitHub release and
# installs it:
#   Fedora, RHEL-likes, openSUSE  -> .rpm with dnf / zypper   (needs sudo)
#   Debian, Ubuntu, Mint, Pop!_OS -> .deb with apt            (needs sudo)
#   anything else                 -> AppImage in ~/.local/bin (no sudo)
# Works on x86_64 and aarch64. Every download is checked against the
# release's SHA256SUMS before it is installed.
#
# Options (after `sh -s --` when piping):
#   --appimage        install the AppImage even where a .deb/.rpm would fit
#   --version vX.Y.Z  install that release instead of the latest
#   --uninstall       remove CorrosionShell however it was installed
#   --help
#
# Environment:
#   CORROSIONSHELL_VERSION       same as --version
#   CORROSIONSHELL_DOWNLOAD_URL  fetch packages and SHA256SUMS from here
#                                instead of GitHub (used by CI)
set -eu

REPO="acidz67/corrosionshell"
APP_ID="io.github.acidz67.CorrosionShell"
MIN_GLIBC="2.39"

if [ -t 2 ]; then B=$(printf '\033[1;'); G="${B}32m"; Y="${B}33m"; R="${B}31m"; N=$(printf '\033[0m')
else G=""; Y=""; R=""; N=""
fi
say() { printf '%s==>%s %s\n' "$G" "$N" "$*" >&2; }
warn() { printf '%swarning:%s %s\n' "$Y" "$N" "$*" >&2; }
die() { printf '%serror:%s %s\n' "$R" "$N" "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

usage() {
    cat <<'USAGE'
Install CorrosionShell from its GitHub releases.

  curl -fsSL https://github.com/acidz67/corrosionshell/releases/latest/download/install.sh | sh -s -- [options]

  --appimage        install the AppImage even where a .deb/.rpm would fit
  --version vX.Y.Z  install that release instead of the latest
  --uninstall       remove CorrosionShell however it was installed
USAGE
}

FORCE_APPIMAGE=0
UNINSTALL=0
VERSION="${CORROSIONSHELL_VERSION:-}"
while [ $# -gt 0 ]; do
    case "$1" in
        --appimage) FORCE_APPIMAGE=1 ;;
        --uninstall) UNINSTALL=1 ;;
        --version) [ $# -ge 2 ] || die "--version needs a value, e.g. --version v0.2.0"; VERSION="$2"; shift ;;
        --version=*) VERSION="${1#*=}" ;;
        -h|--help) usage; echo "See https://github.com/$REPO#install"; exit 0 ;;
        *) die "unknown option: $1 (try --help)" ;;
    esac
    shift
done

# --- privileges -------------------------------------------------------------

SUDO=""
need_root() {
    if [ "$(id -u)" -eq 0 ]; then SUDO=""
    elif have sudo; then SUDO="sudo"
    elif have doas; then SUDO="doas"
    else die "this step needs root, and neither sudo nor doas is installed. Re-run as root, or use --appimage."
    fi
}
# sudo reads the password from the terminal, so this works under `curl | sh`.
as_root() { $SUDO "$@"; }

# --- AppImage locations -----------------------------------------------------

DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
BIN_DIR="$HOME/.local/bin"
APPIMAGE_PATH="$BIN_DIR/corrosionshell"
DESKTOP_FILE="$DATA_HOME/applications/$APP_ID.desktop"
ICON_FILE="$DATA_HOME/icons/hicolor/scalable/apps/$APP_ID.svg"

refresh_desktop_caches() {
    if have update-desktop-database; then update-desktop-database -q "$DATA_HOME/applications" 2>/dev/null || true; fi
    if have gtk-update-icon-cache; then gtk-update-icon-cache -q -t "$DATA_HOME/icons/hicolor" 2>/dev/null || true; fi
}

# --- uninstall --------------------------------------------------------------

if [ "$UNINSTALL" -eq 1 ]; then
    removed=0
    if have rpm && rpm -q corrosionshell >/dev/null 2>&1; then
        need_root
        say "Removing the corrosionshell rpm"
        if have dnf; then as_root dnf remove -y corrosionshell
        elif have zypper; then as_root zypper --non-interactive remove corrosionshell
        else as_root rpm -e corrosionshell
        fi
        removed=1
    fi
    if have dpkg-query && [ "$(dpkg-query -W -f='${Status}' corrosionshell 2>/dev/null || true)" = "install ok installed" ]; then
        need_root
        say "Removing the corrosionshell deb"
        as_root env DEBIAN_FRONTEND=noninteractive apt-get remove -y corrosionshell
        removed=1
    fi
    if [ -e "$APPIMAGE_PATH" ] || [ -e "$DESKTOP_FILE" ]; then
        say "Removing the AppImage from $BIN_DIR"
        rm -f "$APPIMAGE_PATH" "$DESKTOP_FILE" "$ICON_FILE"
        refresh_desktop_caches
        removed=1
    fi
    [ "$removed" -eq 1 ] || die "CorrosionShell doesn't look installed."
    say "CorrosionShell removed. Saved sessions are kept in ~/.config/corrosionshell."
    exit 0
fi

# --- machine checks ---------------------------------------------------------

[ "$(uname -s)" = Linux ] || die "CorrosionShell runs on Linux only."

case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64; DEB_ARCH=amd64 ;;
    aarch64|arm64|armv8*) ARCH=aarch64; DEB_ARCH=arm64 ;;
    *) die "no build for $(uname -m) yet; packages exist for x86_64 and aarch64." ;;
esac

# Packages are built on Ubuntu 24.04, so they need glibc 2.39 or newer.
glibc="$( (getconf GNU_LIBC_VERSION 2>/dev/null || true) | awk '{print $2}')"
if [ -z "$glibc" ]; then
    die "this system doesn't use glibc (musl distros like Alpine aren't supported yet)."
fi
if [ "$(printf '%s\n%s\n' "$MIN_GLIBC" "$glibc" | sort -t. -k1,1n -k2,2n | head -n1)" != "$MIN_GLIBC" ]; then
    die "glibc $glibc is too old; CorrosionShell needs $MIN_GLIBC or newer (Fedora 40+, Debian 13+, Ubuntu 24.04+)."
fi

if have curl; then
    fetch() { curl -fL --retry 3 -sS -o "$2" "$1"; }
elif have wget; then
    fetch() { wget -q -O "$2" "$1"; }
else
    die "curl or wget is needed to download CorrosionShell."
fi
have sha256sum || die "sha256sum (coreutils) is needed to verify the download."

# --- pick a package format --------------------------------------------------

ID=""; ID_LIKE=""; PRETTY_NAME=""
if [ -r /etc/os-release ]; then
    # shellcheck disable=SC1091
    . /etc/os-release
fi
DISTRO=" ${ID:-} ${ID_LIKE:-} "
say "Detected ${PRETTY_NAME:-${ID:-unknown Linux}} on $ARCH"

FORMAT=appimage
if [ "$FORCE_APPIMAGE" -eq 1 ]; then
    FORMAT=appimage
elif [ -e /run/ostree-booted ]; then
    # Silverblue, Kinoite, Bazzite...: dnf can't install into the read-only
    # system, and rpm-ostree layering needs a reboot. The AppImage just works.
    say "Image-based system (ostree): using the AppImage"
    FORMAT=appimage
else
    case "$DISTRO" in
        *" fedora "*|*" rhel "*|*" centos "*|*" rocky "*|*" almalinux "*|*" nobara "*|*" ultramarine "*)
            if have dnf; then FORMAT=rpm-dnf; fi ;;
        *" opensuse"*|*" suse "*|*" sles "*)
            if have zypper; then FORMAT=rpm-zypper; fi ;;
        *" debian "*|*" ubuntu "*)
            if have apt-get; then FORMAT=deb; fi ;;
    esac
fi

# --- download ---------------------------------------------------------------

if [ -n "${CORROSIONSHELL_DOWNLOAD_URL:-}" ]; then
    BASE="${CORROSIONSHELL_DOWNLOAD_URL%/}"
elif [ -n "$VERSION" ]; then
    case "$VERSION" in v*) ;; *) VERSION="v$VERSION" ;; esac
    BASE="https://github.com/$REPO/releases/download/$VERSION"
else
    BASE="https://github.com/$REPO/releases/latest/download"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
trap 'exit 130' INT TERM
# apt downloads as the unprivileged _apt user, which must be able to read it.
chmod 755 "$TMP"

fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" \
    || die "couldn't download the release list from $BASE (no release published yet, or no network?)"

pick() { awk -v re="$1" '$2 ~ re { print $2; exit }' "$TMP/SHA256SUMS"; }
case "$FORMAT" in
    rpm-*) FILE="$(pick "^corrosionshell-.*\\.$ARCH\\.rpm\$")" ;;
    deb) FILE="$(pick "^corrosionshell_.*_$DEB_ARCH\\.deb\$")" ;;
    appimage) FILE="$(pick "^CorrosionShell-.*-$ARCH\\.AppImage\$")" ;;
esac
[ -n "$FILE" ] || die "this release has no $FORMAT package for $ARCH."

say "Downloading $FILE"
fetch "$BASE/$FILE" "$TMP/$FILE" || die "download of $FILE failed."
(cd "$TMP" && awk -v f="$FILE" '$2 == f' SHA256SUMS | sha256sum -c --status) \
    || die "$FILE doesn't match its SHA256SUMS entry; not installing it."
chmod 644 "$TMP/$FILE"

# --- install ----------------------------------------------------------------

case "$FORMAT" in
    rpm-dnf)
        need_root
        say "Installing with dnf"
        # dnf pulls GTK4, libadwaita, VTE and GtkSourceView from the distro
        # repos, and upgrades an older corrosionshell in place.
        as_root dnf install -y "$TMP/$FILE"
        ;;
    rpm-zypper)
        need_root
        say "Installing with zypper"
        as_root zypper --non-interactive install --allow-unsigned-rpm "$TMP/$FILE"
        ;;
    deb)
        need_root
        say "Installing with apt"
        as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y "$TMP/$FILE"
        ;;
    appimage)
        mkdir -p "$BIN_DIR" "$(dirname "$DESKTOP_FILE")" "$(dirname "$ICON_FILE")"
        install -m 755 "$TMP/$FILE" "$APPIMAGE_PATH"
        # Menu entry and icon, taken from inside the AppImage. Extracting
        # needs no FUSE, so this works even where FUSE is missing.
        (cd "$TMP" && "$APPIMAGE_PATH" --appimage-extract "usr/share/icons/hicolor/scalable/apps/$APP_ID.svg" >/dev/null 2>&1) || true
        if [ -f "$TMP/squashfs-root/usr/share/icons/hicolor/scalable/apps/$APP_ID.svg" ]; then
            install -m 644 "$TMP/squashfs-root/usr/share/icons/hicolor/scalable/apps/$APP_ID.svg" "$ICON_FILE"
        fi
        cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=CorrosionShell
GenericName=Remote Connection Client
Comment=SSH, SFTP, FTP and RDP client with tabs, file browser and editor
Exec=$APPIMAGE_PATH
TryExec=$APPIMAGE_PATH
Icon=$APP_ID
Terminal=false
Categories=Network;RemoteAccess;FileTransfer;GTK;
Keywords=ssh;sftp;ftp;ftps;rdp;remote;terminal;server;
StartupNotify=true
StartupWMClass=$APP_ID
EOF
        refresh_desktop_caches
        say "Installed $APPIMAGE_PATH"
        case ":$PATH:" in
            *":$BIN_DIR:"*) ;;
            *) warn "$BIN_DIR isn't on your PATH; the menu entry works, or add it to PATH to run 'corrosionshell' from a terminal." ;;
        esac
        if ! have fusermount3 && ! have fusermount; then
            warn "FUSE isn't installed, which AppImages need to start. Install fuse3 (e.g. 'sudo apt install fuse3'), or run with APPIMAGE_EXTRACT_AND_RUN=1."
        fi
        ;;
esac

say "CorrosionShell is installed. Find it in your applications menu, or run: corrosionshell"
