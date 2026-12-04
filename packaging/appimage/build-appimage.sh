#!/usr/bin/env bash
# Build a CorrosionShell AppImage for the host architecture (x86_64 or aarch64).
#
# Usage: packaging/appimage/build-appimage.sh <version> [binary] [outdir]
#
# Bundles GTK4, libadwaita, VTE and GtkSourceView from the build host (CI uses
# Ubuntu 24.04), so the AppImage runs on any distro with glibc 2.39 or newer.
# Needs: the GTK -dev packages, curl, file, patchelf, dpkg-dev (on Debian/Ubuntu), and either FUSE or
# APPIMAGE_EXTRACT_AND_RUN=1 to run the downloaded tools.
set -euo pipefail
trap 'echo "ERROR: AppImage build failed at line $LINENO (exit $?). The real error is in the lines just above." >&2' ERR

VERSION="${1:?usage: build-appimage.sh <version> [binary] [outdir]}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BINARY="${2:-$REPO_ROOT/target/release/corrosionshell}"
OUTDIR="${3:-$REPO_ROOT/target/packages}"
ARCH="$(uname -m)"
APP_ID="io.github.acidz67.CorrosionShell"
PKG="$REPO_ROOT/packaging"

# Pinned tool versions.
LINUXDEPLOY_TAG="1-alpha-20251107-1"
APPIMAGETOOL_TAG="1.9.1"
GTK_PLUGIN_REV="7a3fbc31a9e5075073ff8790f26effbac5f84453"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
TOOLS="$WORK/tools"
APPDIR="$WORK/AppDir"
mkdir -p "$TOOLS" "$OUTDIR"

fetch() { curl -sSfL --retry 4 -o "$TOOLS/$2" "$1"; chmod +x "$TOOLS/$2"; }
fetch "https://github.com/linuxdeploy/linuxdeploy/releases/download/$LINUXDEPLOY_TAG/linuxdeploy-$ARCH.AppImage" linuxdeploy
fetch "https://github.com/AppImage/appimagetool/releases/download/$APPIMAGETOOL_TAG/appimagetool-$ARCH.AppImage" appimagetool
fetch "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/$GTK_PLUGIN_REV/linuxdeploy-plugin-gtk.sh" linuxdeploy-plugin-gtk.sh
# The AppImage runtime (static, so no libfuse2 needed on the user's machine).
# Only published as a rolling "continuous" build.
fetch "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$ARCH" runtime
# Make the GTK plugin tolerate distros that don't ship every directory it
# copies (Arch's gtk4 has no /usr/lib/gtk-4.0 modules dir; newer gdk-pixbuf
# uses glycin instead of a loaders dir): skip missing sources instead of failing.
sed -i \
    -e 's|^    for elem in "\${src\[@\]}"; do$|&\n        if [ ! -e "$elem" ]; then echo "Skipping missing $elem"; mkdir -p "${dst::-1}${elem/$LD_GTK_LIBRARY_PATH//usr/lib}"; continue; fi|' \
    -e 's#^sed -i "s|\$gdk_pixbuf_moduledir/||g" .*#& || true#' \
    "$TOOLS/linuxdeploy-plugin-gtk.sh"
grep -q "Skipping missing" "$TOOLS/linuxdeploy-plugin-gtk.sh"
export PATH="$TOOLS:$PATH"

# Data files GTK can't find on its own once relocated: GtkSourceView syntax
# definitions and colour schemes, and the Adwaita icon theme (symbolic icons
# used throughout the UI), so the app looks right on non-GNOME desktops too.
mkdir -p "$APPDIR/usr/share/icons"
cp -r /usr/share/gtksourceview-5 "$APPDIR/usr/share/"
# Cursors are left out: they come from the desktop, and are most of the size.
mkdir -p "$APPDIR/usr/share/icons/Adwaita"
for d in index.theme scalable symbolic symbolic-up-to-32 16x16; do
    if [ -e "/usr/share/icons/Adwaita/$d" ]; then
        cp -r "/usr/share/icons/Adwaita/$d" "$APPDIR/usr/share/icons/Adwaita/"
    fi
done
install -Dm644 /usr/share/icons/hicolor/index.theme "$APPDIR/usr/share/icons/hicolor/index.theme"

# App icon in extra sizes (linuxdeploy installs the main one).
for s in 16 32 48 64 128 256 512; do
    install -Dm644 "$PKG/icons/$APP_ID-$s.png" "$APPDIR/usr/share/icons/hicolor/${s}x${s}/apps/$APP_ID.png"
done
install -Dm644 "$PKG/icons/$APP_ID-symbolic.svg" "$APPDIR/usr/share/icons/hicolor/symbolic/apps/$APP_ID-symbolic.svg"
install -Dm644 "$PKG/$APP_ID.metainfo.xml" "$APPDIR/usr/share/metainfo/$APP_ID.appdata.xml"

export DEPLOY_GTK_VERSION=4
# linuxdeploy's bundled strip is too old for libraries linked with packed
# relocations (.relr.dyn, used by Arch, CachyOS and other recent distros) and
# fails on every one. Distro libraries are already stripped, and so is our
# binary (profile.release strip = true), so skip it.
export NO_STRIP=1
# Same story for patchelf: linuxdeploy bundles 0.15, which can corrupt
# libraries with packed relocations when it sets their rpath, and the AppImage
# then crashes inside ld.so at startup. Use the host's (0.18+) instead.
PATCHELF="$(command -v patchelf)" || { echo "ERROR: patchelf is not installed" >&2; exit 1; }
export PATCHELF
linuxdeploy \
    --appdir "$APPDIR" \
    --executable "$BINARY" \
    --desktop-file "$PKG/$APP_ID.desktop" \
    --icon-file "$PKG/icons/$APP_ID.svg" \
    --plugin gtk

# The GTK plugin's runtime hook forces the X11 backend and the plain Adwaita
# GTK theme. Both are GTK3-era workarounds: GTK4 runs natively on Wayland and
# libadwaita does its own styling (and warns when GTK_THEME is set).
sed -i -e '/^export GDK_BACKEND=/d' -e '/^export GTK_THEME=/d' \
    "$APPDIR/apprun-hooks/linuxdeploy-plugin-gtk.sh"

# linuxdeploy gives every bundled library an rpath of $ORIGIN, which is wrong
# for plugins that live three directories below usr/lib: without this the SVG
# pixbuf loader can't find librsvg and every symbolic icon fails to load.
for d in "$APPDIR/usr/lib/gdk-pixbuf-2.0" "$APPDIR/usr/lib/gtk-4.0"; do
    [ -d "$d" ] || continue
    find "$d" -name '*.so' -type f -exec patchelf --set-rpath '$ORIGIN:$ORIGIN/../../..' {} \;
done

# linuxdeploy skips these as "present on every system", but minimal installs
# (e.g. Debian 13 without e2fsprogs or GnuPG) lack them. Both have stable
# ABIs, and the bundled libgcrypt and krb5 need them, so ship them too.
for lib in libgpg-error.so.0 libcom_err.so.2; do
    # Read all of ldconfig's output (an early awk exit makes ldconfig die of
    # SIGPIPE under pipefail), and take the 64-bit copy, not a multilib lib32 one.
    src="$(ldconfig -p | awk -v l="$lib" '$1 == l && /x86-64|AArch64/ && !found { print $NF; found = 1 }')"
    [ -n "$src" ] || { echo "missing $lib on build host"; exit 1; }
    cp -L "$src" "$APPDIR/usr/lib/$lib"
done

OUT="$OUTDIR/CorrosionShell-$VERSION-$ARCH.AppImage"
ARCH="$ARCH" appimagetool --no-appstream --runtime-file "$TOOLS/runtime" "$APPDIR" "$OUT"
if [ ! -s "$OUT" ]; then
    echo "ERROR: appimagetool finished but $OUT was not created. See the output above." >&2
    exit 1
fi
echo "Built $OUT"
