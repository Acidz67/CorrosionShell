#!/usr/bin/env bash
# Run install.sh the way users do (`curl ... | sh`, as a normal user with
# sudo) in a clean container, against locally built packages, then check the
# app landed and that --uninstall removes it.
#
# Usage: packaging/test/install-test.sh <image> <packages-dir> [install.sh options]
#   e.g. install-test.sh fedora:43 target/packages
#        install-test.sh debian:trixie target/packages --appimage
#
# <packages-dir> needs a SHA256SUMS file, like a GitHub release has.
set -euo pipefail

IMAGE="${1:?usage: install-test.sh <image> <packages-dir> [options]}"
PKGDIR="$(realpath "${2:?missing packages dir}")"
shift 2
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
[ -f "$PKGDIR/SHA256SUMS" ] || { echo "no SHA256SUMS in $PKGDIR" >&2; exit 2; }

PORT=8765
python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$PKGDIR" >/dev/null 2>&1 &
SERVER=$!
trap 'kill $SERVER 2>/dev/null || true' EXIT
sleep 1

# shellcheck disable=SC2086
docker run --rm --network host ${SMOKE_DOCKER_ARGS:-} \
    -v "$ROOT/install.sh:/install.sh:ro" \
    -e CORROSIONSHELL_DOWNLOAD_URL="http://127.0.0.1:$PORT" \
    -e OPTS="$*" \
    "$IMAGE" bash -euo pipefail -c '
log() { echo "--- $*"; }
log "preparing a normal user with sudo"
if command -v dnf >/dev/null; then
  dnf install -y -q curl sudo shadow-utils >/dev/null
else
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq && apt-get install -y -q --no-install-recommends curl sudo ca-certificates >/dev/null
fi
useradd -m tester
echo "tester ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/tester

log "curl install.sh | sh -s -- $OPTS"
sudo -u tester -H sh -c "cat /install.sh | CORROSIONSHELL_DOWNLOAD_URL=$CORROSIONSHELL_DOWNLOAD_URL sh -s -- $OPTS"

case " $OPTS " in
  *" --appimage "*)
    test -x /home/tester/.local/bin/corrosionshell
    grep -q "^Exec=/home/tester/.local/bin/corrosionshell$" /home/tester/.local/share/applications/io.github.acidz67.CorrosionShell.desktop
    test -f /home/tester/.local/share/icons/hicolor/scalable/apps/io.github.acidz67.CorrosionShell.svg
    ;;
  *)
    test -x /usr/bin/corrosionshell
    if command -v rpm >/dev/null && rpm -q corrosionshell; then :; else dpkg -s corrosionshell | head -3; fi
    ;;
esac
log "installed"

log "running the installer again (upgrade/reinstall path)"
sudo -u tester -H sh -c "cat /install.sh | CORROSIONSHELL_DOWNLOAD_URL=$CORROSIONSHELL_DOWNLOAD_URL sh -s -- $OPTS"

log "uninstall"
sudo -u tester -H sh -c "sh /install.sh --uninstall"
test ! -e /usr/bin/corrosionshell
test ! -e /home/tester/.local/bin/corrosionshell
log PASS
'
