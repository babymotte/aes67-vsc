#!/bin/bash
# Installs, reinstalls, removes and purges the packages in DEB_DIR and checks the result.
# Usage: test.sh DEB_DIR
# Only for throwaway containers of Debian or Ubuntu, as root: it changes the system.

export DEBIAN_FRONTEND=noninteractive

if [ -d /run/systemd/system ]; then
	echo "This is a running system, not a container" >&2
	exit 1
fi
DEBS="$(readlink -f "$1")"
ARCH=$(dpkg --print-architecture)
PACKAGES=("$DEBS"/snd-aes67vsc-dkms_*_all.deb "$DEBS"/aes67-alsa-vsc_*_"$ARCH".deb)
LINK=/etc/alsa/conf.d/50-aes67vsc.conf
WP05=/etc/wireplumber/wireplumber.conf.d/50-aes67vsc.conf
WP04=/etc/wireplumber/main.lua.d/51-aes67vsc.lua

failed=0
check() {
	local what="$1"
	shift
	if "$@"; then
		echo "ok      $what"
	else
		echo "FAILED  $what"
		failed=1
	fi
}
run() {
	echo "--- $*"
	"$@" >/tmp/output 2>&1 || {
		cat /tmp/output
		echo "FAILED  $*"
		exit 1
	}
}
no() { ! "$@"; }
linked() { [ -L "$1" ] && [ -f "$1" ]; }
absent() { [ ! -e "$1" ] && [ ! -L "$1" ]; }

module_installed() {
	local kernel found=1
	for kernel in /lib/modules/*/build; do
		kernel=$(basename "$(dirname "$kernel")")
		dkms status -m snd-aes67vsc -k "$kernel" | grep -q installed || return 1
		found=0
	done
	return $found
}

wireplumber_configured() {
	case "$(dpkg-query -W -f '${Version}' wireplumber)" in
	0.4.*) linked $WP04 && absent $WP05 ;;
	*) linked $WP05 && absent $WP04 ;;
	esac
}

# WirePlumber exits with 78 if a component it was configured to load is missing or broken
wireplumber_starts() {
	XDG_RUNTIME_DIR=$(mktemp -d) dbus-run-session -- \
		bash -c 'pipewire & sleep 1; timeout 4 wireplumber; code=$?; kill %1; exit $code' >/tmp/output 2>&1
	[ $? -ne 78 ] || {
		cat /tmp/output
		return 1
	}
}

headers=linux-headers-generic
[ "$(. /etc/os-release && echo "$ID")" = ubuntu ] || headers="linux-headers-$ARCH"
run apt-get update
run apt-get install -y --no-install-recommends "$headers" pipewire dbus

run apt-get install -y --no-install-recommends "${PACKAGES[@]}"
check "module installed for every kernel" module_installed
check "service user" id aes67vsc
check "ptp group" getent group ptp
check "alias link" linked $LINK
check "application runs" eval "aes67-rs-alsa-vsc --help >/dev/null"
check "units" systemd-analyze verify aes67-alsa-vsc.service aes67-ptp4l@eth0.service
check "no WirePlumber configuration without WirePlumber" eval "absent $WP04 && absent $WP05"

run apt-get install -y --no-install-recommends wireplumber
check "WirePlumber configured after installing it later" wireplumber_configured
check "WirePlumber accepts the configuration" wireplumber_starts

echo "# changed" >>/etc/aes67-alsa-vsc/config.yaml
run apt-get install -y --reinstall "${PACKAGES[@]}"
check "module installed after reinstalling" module_installed
check "changed config.yaml kept" grep -q "# changed" /etc/aes67-alsa-vsc/config.yaml
check "alias link after reinstalling" linked $LINK
check "WirePlumber configuration after reinstalling" wireplumber_configured

run apt-get remove -y aes67-alsa-vsc snd-aes67vsc-dkms
check "alias link removed" absent $LINK
check "WirePlumber configuration removed" eval "absent $WP04 && absent $WP05"
check "module removed" no eval "find /lib/modules /usr/src -name 'snd-aes67vsc*' | grep ."
check "data kept" [ -d /var/lib/aes67-alsa-vsc ]

run apt-get purge -y aes67-alsa-vsc snd-aes67vsc-dkms
check "data purged" absent /var/lib/aes67-alsa-vsc
check "configuration purged" absent /etc/aes67-alsa-vsc

exit $failed
