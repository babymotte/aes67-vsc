#!/bin/bash
# Builds the Debian packages aes67-alsa-vsc and snd-aes67vsc-dkms from a release archive.
# Usage: build.sh ARCHIVE_DIR VERSION OUT_DIR
#   ARCHIVE_DIR  an unpacked aes67-rs-alsa-vsc release archive; its binary decides the architecture
#   VERSION      the version of the application's package; the module's package has the module's, with
#                MODULE_REVISION

set -e

ARCHIVE="$1"
VERSION="$2"
OUT="$3"
if [ ! -f "$ARCHIVE/aes67-rs-alsa-vsc" ] || [ -z "$VERSION" ] || [ -z "$OUT" ]; then
	echo "Usage: $0 ARCHIVE_DIR VERSION OUT_DIR" >&2
	exit 1
fi
HERE="$(dirname "$(readlink -f "$0")")"
MAINTAINER="Michael Bachmann <mbachmann@bbmsoft.net>"
URL="https://github.com/babymotte/aes67-vsc"
MODULE_VERSION=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"$/\1/p' "$ARCHIVE/snd-aes67vsc/dkms.conf")
# Increase this when only the packaging of the module changes, and set it back to 1 with a new
# MODULE_VERSION; otherwise the change reaches neither the apt repository nor existing installations.
MODULE_REVISION=1

BIN="$ARCHIVE/aes67-rs-alsa-vsc"
case "$(LC_ALL=C readelf -h "$BIN" | sed -n 's/^ *Machine: *//p')" in
*X86-64*) ARCH=amd64 ;;
AArch64) ARCH=arm64 ;;
*)
	echo "$BIN is for an unsupported architecture" >&2
	exit 1
	;;
esac
GLIBC=$(LC_ALL=C readelf -V "$BIN" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -Vu | tail -1)

umask 022
mkdir -p "$OUT"
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT

# finish ROOT PACKAGE VERSION ARCH: adds the checksums and builds the package
finish() {
	(cd "$1" && find . -path ./DEBIAN -prune -o -type f -printf '%P\0' | sort -z | xargs -0 md5sum >DEBIAN/md5sums)
	dpkg-deb --root-owner-group -Zxz --build "$1" "$OUT/$2_$3_$4.deb"
}

# kernel module
root="$tmp/module"
install -d "$root/DEBIAN"
install -Dm644 -t "$root/usr/src/snd-aes67vsc-$MODULE_VERSION" \
	"$ARCHIVE"/snd-aes67vsc/{aes67vsc.c,aes67vsc_uapi.h,Kbuild,Makefile,dkms.conf}
install -Dm644 "$HERE/copyright-module" "$root/usr/share/doc/snd-aes67vsc-dkms/copyright"
for script in postinst prerm; do
	sed "s/@MODULE_VERSION@/$MODULE_VERSION/" "$HERE/module.$script" >"$root/DEBIAN/$script"
	chmod 755 "$root/DEBIAN/$script"
done
# The headers cannot depend on the running kernel, so all of Raspberry Pi OS's kernels are recommended:
# one entry each, because an alternative is satisfied by the headers of any other kernel. apt skips
# those that the distribution does not have.
cat >"$root/DEBIAN/control" <<CONTROL
Package: snd-aes67vsc-dkms
Version: $MODULE_VERSION-$MODULE_REVISION
Architecture: all
Maintainer: $MAINTAINER
Section: kernel
Priority: optional
Depends: dkms
Recommends: linux-headers-rpi-v8 | linux-headers-generic | linux-headers-amd64 | linux-headers-arm64, linux-headers-rpi-2712, linux-headers-rpi-v8-rt
Homepage: $URL
Description: AES67 virtual sound card - kernel module source
 The ALSA card of the AES67 virtual sound card. DKMS builds the module for the
 installed kernels, which needs their headers, and again after kernel updates.
CONTROL
finish "$root" snd-aes67vsc-dkms "$MODULE_VERSION-$MODULE_REVISION" all

# application
root="$tmp/app"
install -d "$root/DEBIAN"
"$HERE/../alsa/stage.sh" "$ARCHIVE" "$root"
# The configuration for WirePlumber 0.5 keeps 0.4 from starting, so neither is where WirePlumber
# finds it: package-setup links the one for the installed version.
rm -r "$root/usr/share/wireplumber/wireplumber.conf.d"
install -Dm644 -t "$root/usr/share/aes67-alsa-vsc/wireplumber" \
	"$ARCHIVE/wireplumber/50-aes67vsc.conf" "$ARCHIVE/wireplumber/51-aes67vsc.lua"
install -d "$root/usr/share/doc/aes67-alsa-vsc"
cat "$HERE/copyright-app" "$ARCHIVE/LICENSE" >"$root/usr/share/doc/aes67-alsa-vsc/copyright"
for script in postinst prerm postrm; do
	install -m755 "$HERE/app.$script" "$root/DEBIAN/$script"
done
printf '%s\n' /etc/aes67-alsa-vsc/config.yaml /etc/aes67-alsa-vsc/ptp4l.conf >"$root/DEBIAN/conffiles"
# another WirePlumber version may need the other configuration
echo "interest-noawait /usr/bin/wireplumber" >"$root/DEBIAN/triggers"
cat >"$root/DEBIAN/control" <<CONTROL
Package: aes67-alsa-vsc
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Installed-Size: $(du -sk --exclude=DEBIAN "$root" | cut -f1)
Section: sound
Priority: optional
Depends: libc6 (>= $GLIBC), libgcc-s1, systemd, udev, linuxptp, snd-aes67vsc-dkms (>= $MODULE_VERSION)
Homepage: $URL
Description: AES67 virtual sound card, as an ALSA card
 Sends and receives AES67 audio over IP. Applications use it like any other
 sound card; streams and routing are configured in a web UI.
CONTROL
finish "$root" aes67-alsa-vsc "$VERSION" "$ARCH"
