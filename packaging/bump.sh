#!/usr/bin/env bash
# After the GitHub release for a version exists (tag pushed, release workflow done):
#   packaging/bump.sh 0.1.0
# fills in the version and checksums in the Homebrew formula and both AUR PKGBUILDs,
# and regenerates the AUR .SRCINFO files. Then push those to the tap / AUR repos.
set -euo pipefail
ver=${1:?usage: packaging/bump.sh <version, e.g. 0.1.0>}
repo=https://github.com/GeneralHannes/vald
here=$(cd "$(dirname "$0")" && pwd)

sha() { curl -fsSL "$1" | sha256sum | cut -d' ' -f1; }

src=$(sha "$repo/archive/refs/tags/v$ver.tar.gz")
x86=$(sha "$repo/releases/download/v$ver/vald-v$ver-x86_64-unknown-linux-gnu.tar.gz")
arm=$(sha "$repo/releases/download/v$ver/vald-v$ver-aarch64-unknown-linux-gnu.tar.gz")

f=$here/homebrew/vald.rb
sed -i -E "s|/v[0-9.]+\.tar\.gz\"|/v$ver.tar.gz\"|; s|sha256 \"[0-9a-f]+\"|sha256 \"$src\"|" "$f"

for p in vald vald-bin; do
  b=$here/aur/$p/PKGBUILD
  sed -i -E "s/^pkgver=.*/pkgver=$ver/; s/^pkgrel=.*/pkgrel=1/" "$b"
done
sed -i -E "s/^sha256sums=.*/sha256sums=('$src')/" "$here/aur/vald/PKGBUILD"
sed -i -E "s/^sha256sums_x86_64=.*/sha256sums_x86_64=('$x86')/; s/^sha256sums_aarch64=.*/sha256sums_aarch64=('$arm')/" "$here/aur/vald-bin/PKGBUILD"

for p in vald vald-bin; do
  (cd "$here/aur/$p" && makepkg --printsrcinfo > .SRCINFO)
done
echo "updated to $ver: source $src"
