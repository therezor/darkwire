#!/bin/sh
# Builds darkwire_<version>_arm64.deb from the app built for the device and
# the server built for aarch64-unknown-linux-gnu (the release builds it):
#
#   cargo build --release --locked --target aarch64-unknown-linux-musl
#   ./build-deb.sh <server> [out-dir]
#
# Needs dpkg-deb (Debian, Ubuntu, or `brew install dpkg` on a Mac).
set -eu
cd "$(dirname "$0")"

if [ $# -lt 1 ]; then
  echo "usage: $0 <server binary for aarch64-unknown-linux-gnu> [out-dir]" >&2
  exit 2
fi
server=$1
out=${2:-.}
bin=target/aarch64-unknown-linux-musl/release/darkwire
if [ ! -f "$bin" ]; then
  echo "No $bin. Build it first:" >&2
  echo "  cargo build --release --locked --target aarch64-unknown-linux-musl" >&2
  exit 1
fi
# An ELF file for AArch64 (e_machine 0xb7), or the package would install a
# server the device cannot run.
if [ "$(od -An -tx1 -N4 "$server" | tr -d ' ')" != 7f454c46 ] ||
  [ "$(od -An -tx1 -j18 -N1 "$server" | tr -d ' ')" != b7 ]; then
  echo "$server is not an AArch64 Linux binary." >&2
  exit 1
fi
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)

# The app is static. A glibc server needs libc6 at the newest symbol version
# it calls, and libgcc-s1 when it links it, or dpkg would install it where it
# cannot start.
depends=ca-certificates
glibc=$(LC_ALL=C grep -a -o 'GLIBC_2\.[0-9][0-9]*' "$server" | sort -u -t . -k 2,2n | tail -n 1)
if [ -n "$glibc" ]; then
  depends="$depends, libc6 (>= ${glibc#GLIBC_})"
fi
if LC_ALL=C grep -a -q 'libgcc_s\.so\.1' "$server"; then
  depends="$depends, libgcc-s1"
fi

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
# mktemp makes it 0700, and the package's ./ would carry that.
chmod 0755 "$root"

launch=$root/usr/share/APPLaunch
lib=$root/usr/lib/darkwire
units=$root/usr/lib/systemd/system
install -d "$root/DEBIAN" "$launch/applications" "$launch/bin" \
  "$launch/share/images" "$root/usr/share/doc/darkwire" "$lib" "$units"
install -m 0755 "$bin" "$launch/bin/darkwire"
install -m 0644 packaging/darkwire.desktop "$launch/applications/darkwire.desktop"
install -m 0644 packaging/darkwire.png "$launch/share/images/darkwire.png"
install -m 0644 packaging/copyright "$root/usr/share/doc/darkwire/copyright"
install -m 0644 packaging/gh0st-app-NOTICES.txt "$root/usr/share/doc/darkwire/gh0st-app-NOTICES.txt"
install -m 0755 "$server" "$lib/darkwire"
install -m 0644 packaging/device.yaml "$lib/device.yaml"
install -m 0644 packaging/darkwire.socket "$units/darkwire.socket"
install -m 0644 packaging/darkwire.service "$units/darkwire.service"
install -m 0755 packaging/postinst "$root/DEBIAN/postinst"
install -m 0755 packaging/prerm "$root/DEBIAN/prerm"

size=$(du -sk "$root/usr" | cut -f 1)
cat >"$root/DEBIAN/control" <<EOF
Package: darkwire
Version: $version
Architecture: arm64
Maintainer: DarkWire <https://github.com/therezor/darkwire>
Installed-Size: $size
Depends: $depends
Section: APPLaunch
Priority: optional
Homepage: https://github.com/therezor/darkwire
Description: DarkWire for the CardputerZero
 Chat with the agents of a DarkWire server, answer their approvals, and
 manage sessions, files, jobs and settings from the keyboard. The server
 runs on the device too, started by the app's first connection and
 stopped when nothing has used it for a while.
EOF

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$root" "$out/darkwire_${version}_arm64.deb"
