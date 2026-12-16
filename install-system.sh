#!/bin/bash
# The system-wide part of the installation that both modes need: PTP (ptp4l services for every
# interface with hardware timestamping), the ptp and audio groups and the udev rules that give them
# access to the PTP hardware clocks, /dev/cpu_dma_latency and /dev/aes67vsc.
# Run by install.sh and install-alsa.sh.

SYSTEMD_DIR="/etc/systemd/system"

sudo cp ./systemd/ptp4l@.service "$SYSTEMD_DIR" || exit $?
sudo mkdir -p /etc/linuxptp || exit $?
sudo cp ./linuxptp/ptp4l-aes67-vsc.conf /etc/linuxptp/ptp4l-aes67-vsc.conf || exit $?

# create ptp and audio groups
sudo groupadd -f ptp || exit $?
sudo groupadd -f audio || exit $?

# add udev rules
sudo cp ./udev/99-ptp.rules /etc/udev/rules.d/ || exit $?
sudo cp ./udev/99-cpu-dma-latency.rules /etc/udev/rules.d/ || exit $?
sudo cp ./udev/99-aes67vsc.rules /etc/udev/rules.d/ || exit $?

# reload udev rules
sudo udevadm control --reload-rules && sudo udevadm trigger || exit $?

sudo usermod -aG ptp "$USER" || exit $?
sudo usermod -aG audio "$USER" || exit $?

# enable ptp4l service
sudo systemctl daemon-reload || exit $?
for iface in /sys/class/net/*/; do
	name=$(basename "$iface")
	caps=$(ethtool -T "$name" 2>/dev/null)
	if echo "$caps" | grep -q "hardware-transmit\|hardware-receive\|hardware-raw-clock"; then
		sudo systemctl enable --now "ptp4l@$name.service"
		echo "Enabled ptp4l@$name.service for interface $name"
	fi
done
