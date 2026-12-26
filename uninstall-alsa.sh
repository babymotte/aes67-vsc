#!/bin/bash
# Removes what install-alsa.sh installed. The configuration (/etc/aes67-alsa-vsc), the data
# (/var/lib/aes67-alsa-vsc) and the aes67vsc user are kept unless --purge is given. PTP services,
# groups and udev rules stay, JACK mode uses them too.

MODULE_NAME="snd-aes67vsc"
STATE_DIR="/var/lib/aes67-alsa-vsc"
ALIAS_LINK="/etc/alsa/conf.d/50-aes67vsc.conf"

sudo systemctl disable --now aes67-alsa-vsc.service 2>/dev/null

# the link goes first: once the alias file is gone, a remaining link breaks ALSA for every application
if [ -L "$ALIAS_LINK" ] && [ "$(readlink "$ALIAS_LINK")" = "$STATE_DIR/alsa-aliases.conf" ]; then
	sudo rm "$ALIAS_LINK" || exit $?
fi

sudo rm -f /etc/systemd/system/aes67-alsa-vsc.service /usr/local/bin/aes67-rs-alsa-vsc
sudo rm -rf /usr/local/share/aes67-alsa-vsc
sudo rm -f /etc/wireplumber/wireplumber.conf.d/50-aes67vsc.conf /etc/wireplumber/main.lua.d/51-aes67vsc.lua /usr/local/share/wireplumber/scripts/aes67vsc.lua
sudo systemctl daemon-reload

sudo rmmod snd_aes67vsc 2>/dev/null
if command -v dkms >/dev/null; then
	for version in $(dkms status -m "$MODULE_NAME" | sed -E 's/^[^/,]+[/,] *([^,:]+).*/\1/' | sort -u); do
		sudo dkms remove -m "$MODULE_NAME" -v "$version" --all
		sudo rm -rf "/usr/src/$MODULE_NAME-$version"
	done
fi

if [ "$1" = "--purge" ]; then
	sudo rm -rf /etc/aes67-alsa-vsc "$STATE_DIR"
	sudo userdel aes67vsc 2>/dev/null
fi
