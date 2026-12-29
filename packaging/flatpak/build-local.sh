#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the Flatpak from the current commit and install it for this user.
#
#   packaging/flatpak/build-local.sh [out-dir] [--bundle] [--no-install]
#
# Makes the vendored tarball with scripts/release.sh (so the Flatpak is built
# from exactly what a release would ship, which means the tree must be clean:
# commit first), lays it beside a copy of the
# manifest, and runs flatpak-builder from Flathub's org.flatpak.Builder with
# the network off. Nothing is written into the repository. --bundle also writes
# out-dir/io.owlery.Owlery.flatpak, a single file another machine can install.
#
# Needs, once, per user:
#   flatpak install --user flathub org.flatpak.Builder org.gnome.Sdk//51 \
#     org.gnome.Platform//51 org.freedesktop.Sdk.Extension.rust-stable//26.08
set -euo pipefail

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
out=
bundle=
install=--install
for arg in "$@"; do
  case "$arg" in
    --bundle) bundle=1 ;;
    --no-install) install= ;;
    -*) echo "build-local: unknown option $arg" >&2; exit 2 ;;
    *) [ -z "$out" ] || { echo "build-local: one out-dir only" >&2; exit 2; }; out=$arg ;;
  esac
done
out=${out:-$(mktemp -d -t owlery-flatpak.XXXXXX)}
mkdir -p "$out"
out=$(cd "$out" && pwd -P)
if [ -n "$(ls -A "$out")" ]; then
  echo "build-local: $out is not empty. Give a new output directory." >&2
  exit 1
fi
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml")
"$repo/scripts/release.sh" "$version" --out "$out/release" --no-build-check
cp "$out/release/owlery-$version-vendored.tar.gz" "$out/owlery-vendored.tar.gz"
cp "$repo/packaging/flatpak/io.owlery.Owlery.yml" "$out/"

cd "$out"
# org.flatpak.Builder is itself sandboxed: its /tmp is its own and it starts in
# $HOME. Share the work directory with it and start it there.
builder=(flatpak run --filesystem="$out" --cwd="$out")
# The manifest is the thing Flathub's linter reviews; ask it first.
"${builder[@]}" --command=flatpak-builder-lint org.flatpak.Builder manifest io.owlery.Owlery.yml ||
  echo "build-local: the linter has remarks (above); building anyway" >&2
"${builder[@]}" org.flatpak.Builder --user $install --disable-rofiles-fuse \
  --repo=repo --state-dir=.flatpak-builder build io.owlery.Owlery.yml
if [ -n "$bundle" ]; then
  flatpak build-bundle repo io.owlery.Owlery.flatpak io.owlery.Owlery
fi
echo "build-local: built $version from $(git -C "$repo" rev-parse --short HEAD) in $out"
