#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Build the Arch package in a clean Arch container, install it in a second one
# that has never seen Owlery, boot that one, and prove the installed daemon
# moves bytes. Needs root (systemd-nspawn), and nothing but systemd, curl, tar
# and pacman-key on the host:
#
#   sudo /abs/path/to/packaging/arch/fresh-install/run.sh <build-dir> <report-dir> [--keep]
#
# <build-dir> holds the PKGBUILD and the source tarball, as `build-local.sh`
# lays them out (run it with `-- --nobuild` to stop before building here).
# <report-dir> receives report.txt, the logs, and the built package.
#
# The containers live under /var/lib/machines/owlery-fresh-* and are removed at
# the end unless --keep is given. The second one boots with a private network:
# its sshd, which plays the remote server, is reachable from nowhere else.
set -euo pipefail

[ "$(id -u)" = 0 ] || { echo "run.sh: needs root (use sudo)" >&2; exit 1; }
[ $# -ge 2 ] || { echo "usage: run.sh <build-dir> <report-dir> [--keep]" >&2; exit 1; }
BUILD_IN=$(realpath "$1"); OUT=$(realpath "$2"); KEEP=${3:-}
HERE=$(cd "$(dirname "$(realpath "$0")")" && pwd)
PATH=/usr/local/sbin:/usr/local/bin:/usr/bin

BASE=/var/lib/machines/owlery-fresh-base
BUILDER=/var/lib/machines/owlery-fresh-build
FRESH=/var/lib/machines/owlery-fresh
MACHINE=owlery-fresh
MARK=.owlery-fresh-install-test
MIRROR=https://geo.mirror.pkgbuild.com
# Owned by whoever owns the folder it goes in: the script runs as root, and the
# results are for the user who asked. Created first, because stat on a path
# that does not exist yet ended the run under `set -e` with no message.
mkdir -p "$OUT"
OWNER=$(stat -c %u:%g "$(dirname "$OUT")")
exec > >(tee "$OUT/run.log") 2>&1
say() { printf '\n== %s\n' "$*"; }

# Only ever remove a tree this script made: the marker is written at creation.
remove_tree() {
  local dir=$1
  case "$dir" in /var/lib/machines/owlery-fresh*) ;; *) echo "refusing to remove $dir" >&2; return 1 ;; esac
  [ -e "$dir" ] || return 0
  [ -f "$dir/$MARK" ] || { echo "refusing to remove $dir: no $MARK in it" >&2; return 1; }
  rm -rf --one-file-system "$dir"
}

cleanup() {
  machinectl terminate "$MACHINE" >/dev/null 2>&1 || true
  for _ in $(seq 1 50); do machinectl show "$MACHINE" >/dev/null 2>&1 || break; sleep 0.2; done
  if [ "$KEEP" != --keep ]; then
    remove_tree "$FRESH" || true; remove_tree "$BUILDER" || true; remove_tree "$BASE" || true
  fi
  chown -R "$OWNER" "$OUT" || true
}
trap cleanup EXIT

nspawn() { systemd-nspawn --quiet --register=no --pipe "$@"; }

say "A clean Arch base"
for d in "$FRESH" "$BUILDER" "$BASE"; do remove_tree "$d"; done
work=$(mktemp -d /var/tmp/owlery-fresh.XXXXXX)
curl -fsSL -A Mozilla/5.0 -o "$work/bootstrap.tar.zst" "$MIRROR/iso/latest/archlinux-bootstrap-x86_64.tar.zst"
curl -fsSL -A Mozilla/5.0 -o "$work/bootstrap.tar.zst.sig" "$MIRROR/iso/latest/archlinux-bootstrap-x86_64.tar.zst.sig"
# Signed by an Arch release key, checked against the host's pacman keyring.
pacman-key --verify "$work/bootstrap.tar.zst.sig" "$work/bootstrap.tar.zst"
mkdir -p "$BASE"; touch "$BASE/$MARK"
tar --zstd -xf "$work/bootstrap.tar.zst" -C "$BASE" --strip-components=1 --numeric-owner
rm -rf "$work"
echo "Server = $MIRROR/\$repo/os/\$arch" > "$BASE/etc/pacman.d/mirrorlist"
nspawn -D "$BASE" bash -ec '
  pacman-key --init >/dev/null 2>&1
  pacman-key --populate archlinux >/dev/null 2>&1
  pacman -Syu --noconfirm --noprogressbar >/dev/null
  pacman -Q systemd pacman'

say "Build in a clean container (base-devel + what the PKGBUILD names, nothing else)"
cp -a --reflink=auto "$BASE" "$BUILDER"
mkdir -p "$BUILDER/build"
cp "$BUILD_IN/PKGBUILD" "$BUILD_IN/owlery.install" "$BUILD_IN"/owlery-*.tar.gz "$BUILDER/build/"
nspawn -D "$BUILDER" bash -ec '
  pacman -S --noconfirm --noprogressbar --needed base-devel namcap >/dev/null
  useradd -m builder
  echo "builder ALL=(ALL) NOPASSWD: /usr/bin/pacman" > /etc/sudoers.d/builder
  chown -R builder: /build
  cd /build
  runuser -u builder -- makepkg --syncdeps --noconfirm --skipchecksums --noprogressbar
  echo "-- namcap"
  namcap PKGBUILD || true
  namcap owlery-*.pkg.tar.zst || true' 2>&1 | tee "$OUT/build.log" | grep -Ev '^\s+(Compiling|Downloaded|Downloading|Running|Finished)|^test .* ok$' || true
PKG=
for candidate in "$BUILDER"/build/owlery-[0-9]*.pkg.tar.zst; do
  [ -f "$candidate" ] || continue
  [ -z "$PKG" ] || { echo "FAIL: more than one package in the build directory"; exit 1; }
  PKG=$candidate
done
[ -f "$PKG" ] || { echo "FAIL: no package was built; see build.log"; exit 1; }
cp "$PKG" "$OUT/"
echo "built: $(basename "$PKG")"

say "Install in a container that has never seen Owlery"
cp -a --reflink=auto "$BASE" "$FRESH"
cp "$PKG" "$FRESH/root/owlery.pkg.tar.zst"
install -m755 "$HERE/inside-root.sh" "$FRESH/root/inside-root.sh"
install -m755 "$HERE/inside-user.sh" "$FRESH/root/inside-user.sh"
nspawn -D "$FRESH" bash -ec '
  # The package and its declared dependencies. `pacman -U` resolves them.
  pacman -U --noconfirm --noprogressbar /root/owlery.pkg.tar.zst >/dev/null
  pacman -Qi owlery | grep -E "^(Name|Version|Depends On|Installed Size)"
  # Test tooling only: a headless compositor to give the window somewhere to map,
  # and the validators. None of it is something Owlery needs.
  pacman -S --noconfirm --noprogressbar --needed sway wtype desktop-file-utils >/dev/null'

say "Boot it"
systemd-nspawn --quiet -b -D "$FRESH" -M "$MACHINE" --private-network --console=pipe \
  </dev/null >"$OUT/boot.log" 2>&1 &
for _ in $(seq 1 150); do
  state=$(systemctl -M "$MACHINE" is-system-running 2>/dev/null || true)
  case "$state" in running|degraded) break ;; esac
  sleep 0.4
done
echo "container state: ${state:-unreachable}"
case "${state:-}" in running|degraded) ;; *) echo "FAIL: the container did not boot; see boot.log"; exit 1 ;; esac

rc=0
systemd-run -M "$MACHINE" --quiet --wait --pipe /root/inside-root.sh 2>&1 | tee "$OUT/report.txt" || rc=$?
cp "$FRESH/root/"*.log "$OUT/" 2>/dev/null || true

say "Result"
grep -E '^(PASS|FAIL|NOTE)' "$OUT/report.txt" || true
if grep -q '^FAIL' "$OUT/report.txt" || [ "$rc" != 0 ]; then
  echo "fresh-install: FAILED (rc=$rc)"; exit 1
fi
echo "fresh-install: all checks passed"
