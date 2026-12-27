#!/bin/bash
# What a package can't do by just containing files. Run by the package manager:
#   package-setup install   after installing or upgrading
#   package-setup remove    before removing (not before upgrading)

ALIAS_FILE="/var/lib/aes67-alsa-vsc/alsa-aliases.conf"
ALIAS_LINK="/etc/alsa/conf.d/50-aes67vsc.conf"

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
remove)
	if running_systemd; then
		systemctl disable --now aes67-alsa-vsc.service
	fi
	if [ "$(readlink "$ALIAS_LINK")" = "$ALIAS_FILE" ]; then
		rm "$ALIAS_LINK"
	fi
	;;
*)
	echo "Usage: $0 install|remove" >&2
	exit 1
	;;
esac
exit 0
