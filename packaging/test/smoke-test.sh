#!/usr/bin/env bash
# Install a CorrosionShell package in a clean container and check it launches.
#
# Usage: packaging/test/smoke-test.sh <image> <package> [screenshot.png]
#   e.g. smoke-test.sh debian:trixie target/packages/corrosionshell_0.1.0-1_amd64.deb
#
# The package (.deb, .rpm or .AppImage) is installed with the image's own
# package manager, so missing or misnamed dependencies fail the test. The app
# then runs on a virtual X display, and the test passes once its main window
# is mapped and the process is still alive a few seconds later.
set -euo pipefail

IMAGE="${1:?usage: smoke-test.sh <image> <package> [screenshot.png]}"
PACKAGE="$(realpath "${2:?missing package}")"
SHOT="${3:-}"
OUTDIR="$(mktemp -d)"

# Extra `docker run` arguments, e.g. for a network proxy (word-split on purpose).
# shellcheck disable=SC2086
docker run --rm ${SMOKE_DOCKER_ARGS:-} \
    -v "$PACKAGE:/pkg/$(basename "$PACKAGE"):ro" \
    -v "$OUTDIR:/out" \
    -e PKG="/pkg/$(basename "$PACKAGE")" \
    -e WANT_SHOT="${SHOT:+1}" \
    "$IMAGE" bash -euo pipefail -c '
log() { echo "--- $*"; }
case "$PKG" in
  *.deb)
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    log "installing $PKG"
    apt-get install -y -q "$PKG"
    apt-get install -y -q --no-install-recommends xvfb x11-utils dbus imagemagick >/dev/null
    CMD=(corrosionshell)
    ;;
  *.rpm)
    log "installing $PKG"
    dnf install -y -q "$PKG"
    dnf install -y -q xorg-x11-server-Xvfb xwininfo dbus-daemon ImageMagick >/dev/null
    CMD=(corrosionshell)
    ;;
  *.AppImage)
    # No GTK here: it must all come from the AppImage. Only what AppImages
    # assume every desktop has is installed: X11/Wayland client, fonts, text
    # shaping and OpenGL (see the AppImage excludelist), and the MIME database
    # (without it gdk-pixbuf cannot recognise SVG icons).
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -q --no-install-recommends xvfb x11-utils dbus imagemagick \
      libx11-6 libxcb1 libwayland-client0 libfontconfig1 libfreetype6 \
      libfribidi0 libharfbuzz0b libgl1 libegl1 libgles2 fonts-dejavu-core shared-mime-info >/dev/null
    if dpkg -l libgtk-4-1 >/dev/null 2>&1; then echo "GTK4 leaked into the test image"; exit 1; fi
    cp "$PKG" /tmp/app.AppImage && chmod +x /tmp/app.AppImage
    export APPIMAGE_EXTRACT_AND_RUN=1   # no FUSE inside containers
    CMD=(/tmp/app.AppImage)
    ;;
  *) echo "unknown package type: $PKG"; exit 2 ;;
esac

if [ "${PKG##*.}" != AppImage ]; then
  log "installed files"
  test -x /usr/bin/corrosionshell
  test -f /usr/share/applications/io.github.acidz67.CorrosionShell.desktop
  test -f /usr/share/icons/hicolor/scalable/apps/io.github.acidz67.CorrosionShell.svg
  test -f /usr/share/icons/hicolor/symbolic/apps/io.github.acidz67.CorrosionShell-symbolic.svg
  test -f /usr/share/icons/hicolor/48x48/apps/io.github.acidz67.CorrosionShell.png
  test -f /usr/share/metainfo/io.github.acidz67.CorrosionShell.metainfo.xml
  echo ok
fi

Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
export DISPLAY=:99 GDK_BACKEND=x11 LIBGL_ALWAYS_SOFTWARE=1 GSK_RENDERER=cairo
export HOME=/root XDG_RUNTIME_DIR=/tmp/xdg && mkdir -p -m 700 "$XDG_RUNTIME_DIR"
sleep 1

log "launching ${CMD[*]}"
dbus-run-session -- "${CMD[@]}" >/tmp/app.log 2>&1 &
PID=$!
for _ in $(seq 1 60); do
  if xwininfo -root -tree 2>/dev/null | grep -q "\"CorrosionShell\""; then break; fi
  if ! kill -0 "$PID" 2>/dev/null; then log "app exited early"; cat /tmp/app.log; exit 1; fi
  sleep 1
done
if ! xwininfo -root -tree | grep -q "\"CorrosionShell\""; then
  log "no CorrosionShell window after 60s"; cat /tmp/app.log; exit 1
fi
sleep 3
if grep -E "Failed to load icon|Unrecognized image file format|cannot open shared object" /tmp/app.log; then
  log "app is missing bundled files"; exit 1
fi
kill -0 "$PID" || { log "app died after mapping its window"; cat /tmp/app.log; exit 1; }
log "window is up"
if [ -n "$WANT_SHOT" ]; then import -window root /out/shot.png; fi
kill "$PID" || true
log "app log"; cat /tmp/app.log
log PASS
'

if [ -n "$SHOT" ] && [ -f "$OUTDIR/shot.png" ]; then cp "$OUTDIR/shot.png" "$SHOT"; fi
rm -rf "$OUTDIR"
