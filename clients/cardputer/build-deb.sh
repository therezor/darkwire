#!/bin/sh
# Builds darkwire_<version>_arm64.deb from the app built for the device:
#
#   cargo build --release --locked --target aarch64-unknown-linux-musl
#   ./build-deb.sh [out-dir]
#
# Needs dpkg-deb (Debian, Ubuntu, or `brew install dpkg` on a Mac). The
# package holds the app only. The server joins it once it can listen on a
# Unix socket and trust the app there (docs/cardputer.md).
set -eu
cd "$(dirname "$0")"

out=${1:-.}
bin=target/aarch64-unknown-linux-musl/release/darkwire
if [ ! -f "$bin" ]; then
  echo "No $bin. Build it first:" >&2
  echo "  cargo build --release --locked --target aarch64-unknown-linux-musl" >&2
  exit 1
fi
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
# mktemp makes it 0700, and the package's ./ would carry that.
chmod 0755 "$root"

launch=$root/usr/share/APPLaunch
install -d "$root/DEBIAN" "$launch/applications" "$launch/bin" \
  "$launch/share/images" "$root/usr/share/doc/darkwire"
install -m 0755 "$bin" "$launch/bin/darkwire"
install -m 0644 packaging/darkwire.desktop "$launch/applications/darkwire.desktop"
install -m 0644 packaging/darkwire.png "$launch/share/images/darkwire.png"
install -m 0644 packaging/copyright "$root/usr/share/doc/darkwire/copyright"

size=$(du -sk "$root/usr" | cut -f 1)
cat >"$root/DEBIAN/control" <<EOF
Package: darkwire
Version: $version
Architecture: arm64
Maintainer: DarkWire <https://github.com/therezor/darkwire>
Installed-Size: $size
Section: APPLaunch
Priority: optional
Homepage: https://github.com/therezor/darkwire
Description: DarkWire for the CardputerZero
 Chat with the agents of a DarkWire server, answer their approvals, and
 manage sessions, files, jobs and settings from the keyboard.
EOF

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$root" "$out/darkwire_${version}_arm64.deb"
