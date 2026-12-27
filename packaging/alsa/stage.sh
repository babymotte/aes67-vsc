#!/bin/bash
# Puts the files of the aes67-alsa-vsc package into DEST, with the paths they have on a system.
# Usage: stage.sh ARCHIVE_DIR DEST
#   ARCHIVE_DIR  an unpacked aes67-rs-alsa-vsc release archive
# The files are the same for every distribution, so all package formats use this script.

set -e

ARCHIVE="$1"
DEST="$2"
if [ ! -f "$ARCHIVE/aes67-rs-alsa-vsc" ] || [ -z "$DEST" ]; then
	echo "Usage: $0 ARCHIVE_DIR DEST" >&2
	exit 1
fi
HERE="$(dirname "$(readlink -f "$0")")"

install -Dm755 "$ARCHIVE/aes67-rs-alsa-vsc" "$DEST/usr/bin/aes67-rs-alsa-vsc"
install -d "$DEST/usr/share/aes67-alsa-vsc"
cp -R "$ARCHIVE/html" "$DEST/usr/share/aes67-alsa-vsc/html"
install -Dm644 "$ARCHIVE/config.yaml" "$DEST/etc/aes67-alsa-vsc/config.yaml"

# the unit of install-alsa.sh, which installs to /usr/local
install -d "$DEST/usr/lib/systemd/system"
sed 's#/usr/local/#/usr/#g' "$ARCHIVE/systemd/aes67-alsa-vsc.service" >"$DEST/usr/lib/systemd/system/aes67-alsa-vsc.service"
chmod 644 "$DEST/usr/lib/systemd/system/aes67-alsa-vsc.service"

# ptp4l; not named ptp4l@.service, because Debian's linuxptp package has a unit of that name
install -Dm644 "$HERE/aes67-ptp4l@.service" "$DEST/usr/lib/systemd/system/aes67-ptp4l@.service"
install -Dm644 "$ARCHIVE/linuxptp/ptp4l-aes67-vsc.conf" "$DEST/etc/aes67-alsa-vsc/ptp4l.conf"

# user, groups, device permissions, state
install -Dm644 "$HERE/sysusers.conf" "$DEST/usr/lib/sysusers.d/aes67-alsa-vsc.conf"
install -Dm644 "$HERE/tmpfiles.conf" "$DEST/usr/lib/tmpfiles.d/aes67-alsa-vsc.conf"
install -d "$DEST/usr/lib/udev/rules.d"
for rules in "$ARCHIVE"/udev/*.rules; do
	# awk ends every line with a newline, also a last one without
	awk 1 "$rules"
done >"$DEST/usr/lib/udev/rules.d/99-aes67-alsa-vsc.rules"
chmod 644 "$DEST/usr/lib/udev/rules.d/99-aes67-alsa-vsc.rules"

# WirePlumber 0.5 and later; packages for distributions with 0.4 need 51-aes67vsc.lua instead
install -Dm644 "$ARCHIVE/wireplumber/aes67vsc.lua" "$DEST/usr/share/wireplumber/scripts/aes67vsc.lua"
install -Dm644 "$ARCHIVE/wireplumber/50-aes67vsc.conf" "$DEST/usr/share/wireplumber/wireplumber.conf.d/50-aes67vsc.conf"

install -Dm755 "$HERE/package-setup.sh" "$DEST/usr/lib/aes67-alsa-vsc/package-setup"
