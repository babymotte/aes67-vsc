#!/bin/bash

BIN="./target/release/aes67-rs-jack-vsc"
WEB_APP="./aes67-rs-vsc-web-ui/dist"
CONFIG_DIR="$HOME/.config/aes67-jack-vsc"
DATA_DIR="$HOME/.local/share/aes67-jack-vsc"
BIN_DIR="$HOME/.local/bin"
SYSTEMD_USER_DIR="$HOME/.config/systemd/user"

# build the application
cargo build --package aes67-rs-jack-vsc --release || exit $?
cd aes67-rs-vsc-web-ui && npm install && npm run build && cd .. || exit $?

# create directories
mkdir -p "$CONFIG_DIR/routing" || exit $?
mkdir -p "$DATA_DIR/data" || exit $?
mkdir -p "$DATA_DIR/html" || exit $?
mkdir -p "$BIN_DIR" || exit $?
mkdir -p "$SYSTEMD_USER_DIR" || exit $?

# clear old files
rm -rf "$DATA_DIR/html/*"

systemctl --user stop aes67-pipewire-vsc.service
systemctl --user stop aes67-jack-vsc.service
# the modes are mutually exclusive
if systemctl list-unit-files aes67-alsa-vsc.service >/dev/null 2>&1; then
	sudo systemctl disable --now aes67-alsa-vsc.service
fi

# copy files
cp -r "$WEB_APP"/* "$DATA_DIR/html/" || exit $?
cp "$BIN" "$BIN_DIR" || exit $?
cp ./config.yaml "$CONFIG_DIR" || exit $?
cp ./systemd/aes67-jack-vsc.service "$SYSTEMD_USER_DIR" || exit $?

# set permissions
sudo setcap 'cap_net_bind_service+ep cap_sys_nice+ep cap_sys_time+ep cap_net_admin+ep cap_ipc_lock+ep' "$BIN_DIR/aes67-rs-jack-vsc" || exit $?

./install-system.sh || exit $?

# enable service
systemctl --user daemon-reload || exit $?
systemctl --user enable --now aes67-jack-vsc.service || exit $?

echo "Open http://localhost:43567 in your browser"
