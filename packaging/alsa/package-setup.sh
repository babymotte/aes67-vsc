#!/bin/bash
# What a package can't do by just containing files. Run by the package manager:
#   package-setup install   after installing or upgrading
#   package-setup wireplumber   on Debian, after installing, and when WirePlumber's version changes
#   package-setup remove    before removing (not before upgrading)

ALIAS_FILE="/var/lib/aes67-alsa-vsc/alsa-aliases.conf"
ALIAS_LINK="/etc/alsa/conf.d/50-aes67vsc.conf"

WP_FILES="/usr/share/aes67-alsa-vsc/wireplumber"
WP_CONFIG="/etc/wireplumber"

# removes the links made by link_wireplumber
unlink_wireplumber() {
	local link
	for link in "$WP_CONFIG/wireplumber.conf.d/50-aes67vsc.conf" "$WP_CONFIG/main.lua.d/51-aes67vsc.lua"; do
		if [ "$(readlink "$link")" = "$WP_FILES/$(basename "$link")" ]; then
			rm "$link"
		fi
	done
}

# link_wireplumber DIR FILE
link_wireplumber() {
	if [ ! -e "$WP_CONFIG/$1/$2" ]; then
		mkdir -p "$WP_CONFIG/$1"
		ln -s "$WP_FILES/$2" "$WP_CONFIG/$1/$2"
	fi
}

running_systemd() { [ -d /run/systemd/system ]; }

case "$1" in
install)
	systemd-sysusers aes67-alsa-vsc.conf
	systemd-tmpfiles --create aes67-alsa-vsc.conf

	# alsa-lib reads the channel groups' devices through this link. A link that points nowhere breaks
	# ALSA for every application, so it is only made once the file exists. One that points elsewhere
	# was made by the user.
	if [ -L "$ALIAS_LINK" ] || [ -e "$ALIAS_LINK" ]; then
		if [ "$(readlink "$ALIAS_LINK")" != "$ALIAS_FILE" ]; then
			echo "$ALIAS_LINK exists already and is kept; the channel groups' ALSA devices are only available if it links to $ALIAS_FILE."
		fi
	elif [ -f "$ALIAS_FILE" ]; then
		mkdir -p "$(dirname "$ALIAS_LINK")"
		ln -s "$ALIAS_FILE" "$ALIAS_LINK"
	fi

	if running_systemd; then
		systemctl daemon-reload
		udevadm control --reload
		udevadm trigger --subsystem-match=ptp --subsystem-match=misc
	fi

	# files of install-alsa.sh take precedence over the package's
	if [ -e /etc/systemd/system/aes67-alsa-vsc.service ]; then
		echo "WARNING: /etc/systemd/system/aes67-alsa-vsc.service from install-alsa.sh overrides this package. Run uninstall-alsa.sh, then install the package again."
	fi
	;;
wireplumber)
	# WirePlumber 0.4 does not start with the configuration for 0.5
	unlink_wireplumber
	case "$(wireplumber --version 2>/dev/null | sed -n 's/^Linked with libwireplumber \([0-9]*\.[0-9]*\).*/\1/p')" in
	"") ;;
	0.4) link_wireplumber main.lua.d 51-aes67vsc.lua ;;
	*) link_wireplumber wireplumber.conf.d 50-aes67vsc.conf ;;
	esac
	;;
remove)
	unlink_wireplumber
	if running_systemd; then
		systemctl disable --now aes67-alsa-vsc.service
	fi
	if [ "$(readlink "$ALIAS_LINK")" = "$ALIAS_FILE" ]; then
		rm "$ALIAS_LINK"
	fi
	;;
*)
	echo "Usage: $0 install|wireplumber|remove" >&2
	exit 1
	;;
esac
exit 0
