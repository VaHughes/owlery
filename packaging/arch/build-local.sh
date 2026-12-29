#!/usr/bin/env bash
# Build the Arch package from the current commit, before any release exists.
#
#   packaging/arch/build-local.sh [--source-only] [out-dir] [-- makepkg flags...]
#
# Writes the tarball the PKGBUILD's `source` names from `git archive HEAD`, so
# the package is built from exactly what is committed: uncommitted changes are
# not in it, and the script refuses to pretend otherwise. Nothing is written
# into the repository; everything lands in out-dir (default: a fresh temp dir).
# With --source-only it stops once the PKGBUILD and tarball are laid out, which
# is what `fresh-install/run.sh` takes as its build directory.
set -euo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
source_only=
[ "${1:-}" = "--source-only" ] && { source_only=1; shift; }
out=
[ $# -gt 0 ] && [ "$1" != "--" ] && { out=$1; shift; }
[ "${1:-}" = "--" ] && shift
out=${out:-$(mktemp -d -t owlery-pkg.XXXXXX)}

if [ -n "$(git -C "$repo" status --porcelain)" ]; then
  echo "build-local: the working tree has uncommitted changes, which the package" >&2
  echo "would not contain. Commit or stash them first." >&2
  exit 1
fi

mkdir -p "$out"
out=$(cd "$out" && pwd -P)
if [ -n "$(ls -A "$out")" ]; then
  echo "build-local: $out is not empty. Give a new output directory." >&2
  exit 1
fi
cp "$repo/packaging/arch/PKGBUILD" "$repo/packaging/arch/owlery.install" "$out/"
pkgver=$(sed -n 's/^pkgver=//p' "$out/PKGBUILD")
git -C "$repo" archive --format=tar.gz --prefix="owlery-$pkgver/" \
  -o "$out/owlery-$pkgver.tar.gz" HEAD

if [ -n "$source_only" ]; then
  echo "build-local: source for $(git -C "$repo" rev-parse --short HEAD) laid out in $out"
  exit 0
fi

cd "$out"
makepkg --skipchecksums "$@"
echo "build-local: built from $(git -C "$repo" rev-parse --short HEAD) in $out"
ls -1 "$out"/*.pkg.tar.*
