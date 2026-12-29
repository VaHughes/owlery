#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Make source releases and optional Linux packages from the same tree.
#
#   scripts/release.sh VERSION [--out DIR] [--sign KEY | --preview] [--arch] [--flatpak] [--no-build-check]
#
# --preview snapshots all non-ignored changes in a temporary Git index. It does
# not stage or commit anything. Preview archives are for local testing only.
# The normal path still requires a clean checkout. Neither mode installs.
# Set OWLERY_ARCH_IMAGE to a local Arch build image for an isolated,
# network-free makepkg run. The image needs makepkg and the PKGBUILD's
# dependencies. Plain makepkg records the host package list in .BUILDINFO.
#
# Writes into DIR (default: a fresh temp dir; never the repository):
#
#   owlery-VERSION.tar.gz           the source, normally `git archive HEAD`
#   owlery-VERSION-vendored.tar.gz  the same plus every crate it depends on
#                                   (`cargo vendor`), so it builds offline:
#                                   what Flatpak and distro builders need
#   owlery-*.pkg.tar.zst             Arch package with --arch
#   io.owlery.Owlery.flatpak        standalone bundle with --flatpak
#   SHA256SUMS                      covers every artifact
#   SHA256SUMS.asc                  a detached, armored GPG signature of
#                                   SHA256SUMS, only with --sign KEY
#   owlery-release.asc              public certificate for the signer
#
# It refuses, rather than produce something misleading, when:
#   - the tree has uncommitted changes (they would not be in the archive);
#   - VERSION disagrees with Cargo.toml, Cargo.lock, the PKGBUILD or the
#     AppStream <release> list;
#   - an unpacked artifact holds anything scripts/check-artifact.py refuses:
#     keys, tokens, personal paths, this machine's home directory, rig state;
#   - the vendored tarball does not build with no network and an empty
#     Cargo home (skip with --no-build-check; the build takes a few minutes);
#   - the signature it just made does not verify.
#
# It does not tag, push or upload anything. GNUPGHOME is honoured, which is how
# the signing step is tested with a throwaway key (docs/DEVELOPMENT.md).
set -euo pipefail

usage() { sed -n '3,5p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }

version=
out=
key=
build_check=1
preview=
arch=
flatpak=
while [ $# -gt 0 ]; do
  case "$1" in
    --out) [ $# -ge 2 ] || usage; out=$2; shift 2 ;;
    --sign) [ $# -ge 2 ] || usage; key=$2; shift 2 ;;
    --preview) preview=1; shift ;;
    --arch) arch=1; shift ;;
    --flatpak) flatpak=1; shift ;;
    --no-build-check) build_check=; shift ;;
    -h|--help) usage ;;
    -*) echo "release: unknown option $1" >&2; usage ;;
    *) [ -z "$version" ] || usage; version=$1; shift ;;
  esac
done
[ -n "$version" ] || usage
if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "release: '$version' is not a version like 0.1.0" >&2
  exit 2
fi

repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
# --out is relative to where the script was run from, not to the repository.
if [ -n "$out" ]; then
  mkdir -p "$out"
  out=$(cd "$out" && pwd -P)
fi
cd "$repo"
step() { printf '── %s\n' "$*"; }
die() { echo "release: $*" >&2; exit 1; }

step "tree"
if [ -n "$preview" ]; then
  [ -z "$key" ] || die "cannot sign a preview. Review and commit the source first"
else
  [ -z "$(git status --porcelain)" ] ||
    die "the working tree has uncommitted changes. Use --preview to test them locally"
fi
commit=$(git rev-parse --verify HEAD)
epoch=$(git log -1 --format=%ct "$commit")

step "version $version"
cargo_version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
[ "$cargo_version" = "$version" ] || die "Cargo.toml says $cargo_version"
pkgver=$(sed -n 's/^pkgver=//p' packaging/arch/PKGBUILD)
[ "$pkgver" = "$version" ] || die "packaging/arch/PKGBUILD says pkgver=$pkgver"
grep -q "<release version=\"$version\"" crates/owlery-gtk/data/io.owlery.Owlery.metainfo.xml ||
  die "crates/owlery-gtk/data/io.owlery.Owlery.metainfo.xml has no <release version=\"$version\">"
stale=$(awk -v v="$version" '
  /^name = "owlery/ { name = $3; next }
  name && /^version = / { if ($3 != "\"" v "\"") print name, $3; name = "" }
' Cargo.lock)
[ -z "$stale" ] || die "Cargo.lock still records another version: $stale (run cargo build)"

out=${out:-$(mktemp -d -t owlery-release.XXXXXX)}
case "$out/" in
  "$(pwd -P)/"*) die "--out $out is inside the repository; give a directory outside it" ;;
esac
[ -z "$(ls -A "$out")" ] || die "$out is not empty; give an empty or new --out"
work=$(mktemp -d -t owlery-release-work.XXXXXX)
# Only publish files into the output directory after every check has passed.
trap 'rm -rf "$work"' EXIT
dist=$work/dist
mkdir "$dist"
name=owlery-$version
source_tree=$commit
if [ -n "$preview" ]; then
  step "unsigned working tree preview"
  objects=$(git rev-parse --path-format=absolute --git-path objects)
  mkdir "$work/objects"
  export GIT_OBJECT_DIRECTORY="$work/objects" GIT_ALTERNATE_OBJECT_DIRECTORIES="$objects"
  export GIT_INDEX_FILE="$work/index"
  git read-tree "$commit"
  git -c core.hooksPath=/dev/null add -A -- .
  source_tree=$(git write-tree)
  printf 'LOCAL PREVIEW ONLY\nUnsigned working tree %s based on %s\n' \
    "$source_tree" "$commit" > "$dist/PREVIEW.txt"
fi

step "source tarball"
git archive --format=tar --mtime="@$epoch" --prefix="$name/" "$source_tree" | gzip -n -9 > "$dist/$name.tar.gz"
if [ -n "$preview" ]; then
  unset GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
fi

step "vendored tarball"
mkdir "$work/vendored"
tar -xzf "$dist/$name.tar.gz" -C "$work/vendored"
(
  cd "$work/vendored/$name"
  python3 -B "$repo/scripts/check-artifact.py" . ||
    die "the source holds something that must not ship (above)"
  mkdir -p .cargo
  # `cargo vendor` prints the source replacement the build needs; keep it.
  cargo vendor --locked --versioned-dirs vendor > .cargo/config.toml
)
# Same order and owner everywhere, so the tarball depends only on its contents.
tar --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="@$epoch" \
    -C "$work/vendored" -cf - "$name" | gzip -n -9 > "$dist/$name-vendored.tar.gz"

step "contents"
mkdir "$work/check"
tar -xzf "$dist/$name-vendored.tar.gz" -C "$work/check"
python3 "$repo/scripts/check-artifact.py" "$work/check" --third-party "$name/vendor" ||
  die "the artifacts hold something that must not ship (above)"
# The plain tarball is the vendored one minus vendor/ and .cargo/: make sure.
diff <(tar -tzf "$dist/$name.tar.gz" | sort) \
     <(tar -tzf "$dist/$name-vendored.tar.gz" | grep -v -e "^$name/vendor/" -e "^$name/.cargo/" | sort) ||
  die "the two tarballs disagree about the source"

if [ -n "$build_check" ]; then
  step "offline build of the vendored tarball (a few minutes)"
  mkdir "$work/build" "$work/cargo-home"
  tar -xzf "$dist/$name-vendored.tar.gz" -C "$work/build"
  (
    cd "$work/build/$name"
    CARGO_HOME="$work/cargo-home" CARGO_NET_OFFLINE=true CARGO_TARGET_DIR=target \
      cargo build --frozen --offline --release \
        -p owlery-gtk -p owlery-daemon -p owlery-cli
    for bin in owlery owlery-daemon owlery-askpass owlery-cli; do
      [ -x "target/release/$bin" ] || { echo "release: $bin was not built" >&2; exit 1; }
    done
  )
fi

artifacts=("$name.tar.gz" "$name-vendored.tar.gz")
if [ -n "$arch" ]; then
  step "Arch package"
  mkdir "$work/arch"
  (
    cd "$work/arch"
    cp "$work/check/$name/packaging/arch/"{PKGBUILD,owlery.install} .
    # Use this exact vendored source. Pin the digest outside the archive
    # so the checksum never needs to cover its own value.
    cp "$dist/$name-vendored.tar.gz" .
    hash=$(sha256sum "$name-vendored.tar.gz" | cut -d' ' -f1)
    sed -i -e '/^source=/s/-\$pkgver\.tar\.gz/-$pkgver-vendored.tar.gz/' \
           -e "s/^sha256sums=.*/sha256sums=('$hash')/" PKGBUILD
    grep -q '^source=.*-vendored.tar.gz' PKGBUILD || die "unexpected PKGBUILD source"
    grep -qxF "sha256sums=('$hash')" PKGBUILD || die "could not pin the Arch source"
    if [ -n "${OWLERY_ARCH_IMAGE:-}" ]; then
      podman run --rm --pull=never --network=none --userns=keep-id \
        --volume="$PWD:/build:rw" --workdir=/build \
        --env CARGO_NET_OFFLINE=true --env PKGEXT=.pkg.tar.zst \
        "$OWLERY_ARCH_IMAGE" makepkg --clean
    else
      CARGO_NET_OFFLINE=true PKGEXT=.pkg.tar.zst makepkg --clean
    fi
  )
  package=("$work/arch/$name-"*.pkg.tar.zst)
  [ "${#package[@]}" -eq 1 ] && [ -f "${package[0]}" ] || die "expected one Arch package"
  mkdir "$work/arch-check"
  bsdtar -xf "${package[0]}" -C "$work/arch-check"
  python3 -B "$repo/scripts/check-artifact.py" "$work/arch-check" ||
    die "the Arch package contains private data. Build in a clean environment with OWLERY_ARCH_IMAGE"
  cp "${package[0]}" "$dist/"
  artifacts+=("${package[0]##*/}")
fi

if [ -n "$flatpak" ]; then
  step "Flatpak bundle"
  mkdir "$work/flatpak"
  (
    cd "$work/flatpak"
    cp "$work/check/$name/packaging/flatpak/io.owlery.Owlery.yml" .
    cp "$dist/$name-vendored.tar.gz" owlery-vendored.tar.gz
    if command -v flatpak-builder >/dev/null; then
      builder=(flatpak-builder)
    else
      builder=(flatpak run --filesystem="$PWD" --cwd="$PWD" org.flatpak.Builder)
    fi
    "${builder[@]}" --user --disable-rofiles-fuse --repo=repo --state-dir=.flatpak-builder \
      build io.owlery.Owlery.yml
    flatpak build-bundle repo "$dist/io.owlery.Owlery.flatpak" io.owlery.Owlery
    # Inspect the exact bundle the user installs, including export metadata.
    ostree init --repo=check-repo --mode=archive-z2
    flatpak build-import-bundle check-repo "$dist/io.owlery.Owlery.flatpak"
    ref=$(ostree --repo=check-repo refs | grep '^app/io\.owlery\.Owlery/')
    ostree --repo=check-repo checkout --user-mode "$ref" app
    python3 -B "$repo/scripts/check-artifact.py" app ||
      die "the Flatpak bundle holds something that must not ship"
  )
  artifacts+=(io.owlery.Owlery.flatpak)
fi

if [ -n "$key" ]; then
  step "release public key"
  primary=$(gpg --batch --with-colons --list-keys "$key" |
    awk -F: '$1 == "pub" { primary=1 } primary && $1 == "fpr" { print $10; primary=0 }')
  [[ $primary =~ ^[A-F0-9]{40}([A-F0-9]{24})?$ ]] || die "specify one release signing identity by full fingerprint"
  gpg --batch --armor --export-options export-minimal --export "$primary" > "$dist/owlery-release.asc"
  [ -s "$dist/owlery-release.asc" ] || die "the signing public key could not be exported"
  artifacts+=(owlery-release.asc)
fi

step "checksums"
( cd "$dist" && sha256sum "${artifacts[@]}" > SHA256SUMS && sha256sum -c --quiet SHA256SUMS )

if [ -n "$key" ]; then
  step "signature"
  gpg --batch --yes --local-user "$key" --armor --detach-sign --output "$dist/SHA256SUMS.asc" "$dist/SHA256SUMS"
  # A good signature is not enough: it must be by the key that was asked for,
  # not merely by some key this keyring trusts.
  got=$(gpg --batch --status-fd 1 --verify "$dist/SHA256SUMS.asc" "$dist/SHA256SUMS" 2>/dev/null |
        awk '$2 == "VALIDSIG" { print $3, $NF }')
  [ -n "$got" ] || die "the signature just made does not verify"
  [[ ${got%% *} = "$primary" || ${got##* } = "$primary" ]] ||
    die "the signature verifies, but not as $key"
  signed="signed by $primary"
  echo "Review the public key identities before publication. Use --fingerprint $primary for scripts/stage-site.py"
elif [ -n "$preview" ]; then
  signed="UNSIGNED LOCAL PREVIEW"
else
  signed="UNSIGNED: pass --sign KEY before publishing"
fi

[ -z "$(ls -A "$out")" ] || die "$out changed during the build. Give a new --out"
mv "$dist"/* "$out/"
echo
echo "release: $name from $source_tree in $out ($signed)"
ls -l "$out"
