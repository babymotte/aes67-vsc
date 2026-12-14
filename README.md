# AES67 VSC

A virtual sound card for Linux that sends and receives [AES67](https://en.wikipedia.org/wiki/AES67) audio over IP, written in Rust. Senders and receivers appear as JACK ports, so any JACK or PipeWire application can play to the network or record from it, and everything is configured and monitored in a web UI.

The AES67 implementation itself is a standalone library, `aes67-rs`, that knows nothing about the audio system it is used with. The JACK virtual sound card is one application built on it.

> **Status:** under active development, not released yet. Configuration formats and APIs may change without notice. Linux only.

## Features

- **Senders and receivers**: L16 and L24 audio at 44.1, 48 or 96 kHz, with packet times from 125 µs to 4 ms, any number of channels that fit into a packet.
- **ST 2022-7 redundancy**: streams can be sent and received on two networks at once. A receiver plays whichever copy of a packet arrives first, so it keeps playing without a gap when one network fails.
- **Clock sources**:
  - the PHC (hardware clock) of a network interface, disciplined by [linuxptp](https://linuxptp.sourceforge.net/)'s `ptp4l`, optionally with a second interface's PHC as a fallback. The system clock is never touched.
  - a built-in PTP client (based on [statime](https://github.com/pendulum-project/statime)), for network interfaces without hardware timestamping.
  - the system clock, e.g. when it is already synchronized to PTP by other means.
- **Discovery**: sessions are announced and discovered with SAP. Receivers can be created from a discovered session, from an SDP file on a URL or from pasted SDP content.
- **Robust against network changes**: the sound card starts with network cables unplugged, and streams start working as soon as a link comes up.
- **Monitoring**: per-stream status in the web UI: link state per network, lost and late packets, packet and network delay, the link offset a receiver actually needs, transmit timing of senders and the state of the PTP clocks.
- **RTCP** (optional, per stream): senders send sender reports and list the receivers that report back, with their packet loss, jitter and round trip time; receivers report their reception and show when a sender ended its stream (RTCP BYE).
- **QoS:** sent RTP packets are marked with a configurable DSCP, AF41 (34) by default as AES67 recommends.
- **C API**: `aes67-rs` can be used from C as a shared library.

## Repository layout

| Crate / directory | Purpose |
|---|---|
| [`aes67-rs`](aes67-rs) | The core library: senders, receivers, buffers, clocks (PHC, PTP, system), monitoring. Independent of any audio system. |
| [`aes67-rs-sdp`](aes67-rs-sdp) | Serialization helpers for session descriptions (SDP). |
| [`aes67-rs-discovery`](aes67-rs-discovery) | Session announcement and discovery (SAP). |
| [`aes67-rs-vsc-management-agent`](aes67-rs-vsc-management-agent) | Runs a virtual sound card in-process: its REST API, configuration storage and the state the web UI shows. |
| [`aes67-rs-vsc-web-ui`](aes67-rs-vsc-web-ui) | The web UI (SolidJS). |
| [`aes67-rs-jack-vsc`](aes67-rs-jack-vsc) | The JACK virtual sound card application. Works with JACK2 and with PipeWire's JACK implementation. |
| [`aes67-rs-c`](aes67-rs-c) | C API and headers for `aes67-rs`. |
| [`ptp-management`](ptp-management) | Client for `ptp4l`'s management interface, used to monitor the PTP state of PHCs. |
| [`ptp4l-wrapper`](ptp4l-wrapper) | Starts `ptp4l` from Rust (experimental, not used by the application). |
| [`linuxptp`](linuxptp), [`systemd`](systemd), [`udev`](udev) | Configuration files used by the install script. |

## Requirements

- Linux
- Rust (edition 2024, i.e. Rust 1.85 or newer) and Node.js with npm, to build
- JACK2, or PipeWire with its JACK support (`pipewire-jack`)
- For the PHC clock source: a network interface with hardware timestamping (check with `ethtool -T <interface>`) and linuxptp

## Installation

[`install.sh`](install.sh) builds the application and the web UI and installs both for the current user:

```sh
./install.sh
```

It

- installs the binary to `~/.local/bin`, the web UI to `~/.local/share/aes67-jack-vsc/html` and [`config.yaml`](config.yaml) to `~/.config/aes67-jack-vsc`,
- grants the binary the capabilities it needs (binding to privileged ports, real-time scheduling, clock and network administration),
- adds udev rules that give the `ptp` and `audio` groups access to PHC devices and `/dev/cpu_dma_latency`, and adds the user to both groups,
- installs and starts the `aes67-jack-vsc` systemd user service,
- installs a `ptp4l@<interface>` systemd service and enables it for every interface with hardware timestamping.

It uses `sudo` for the system-wide parts. Log out and back in afterwards for the group changes to take effect, then open <http://localhost:43567>.

## Usage

Everything is configured in the web UI:

1. **Config**: choose the sample rate, the network interface(s) for audio (a secondary one enables ST 2022-7 redundancy) and the clock source, then start the virtual sound card.
2. **Senders**: add a sender, set its channel count, bit depth, packet time and destination, and start it. Its channels appear as JACK input ports that applications can play to.
3. **Receivers**: add a receiver from a discovered session, from SDP or with a blank configuration, and start it. Its channels appear as JACK output ports.
4. **Clock** and **Overview** show the state of the PTP clock and of all streams.

Senders and receivers that were running are started again with the virtual sound card.

### Link offset

The link offset of a receiver is the time from when audio was sampled at the sender to when it is played out. It has to cover the sender's latency, the network delay and the receiver's own processing: with JACK, at least twice the JACK period plus the packet delay. A receiver's status shows the link offset it actually needed recently, so it can be set just above that.

### Clock source: PHC

In PHC mode the media clock follows the PHC of the audio network interface. `ptp4l` must run on that interface and offer its read-only management socket at `/run/ptp4lro-<interface>`, as the installed `ptp4l@<interface>` service does (see [`systemd/ptp4l@.service`](systemd/ptp4l@.service) and [`linuxptp/ptp4l-aes67-vsc.conf`](linuxptp/ptp4l-aes67-vsc.conf); set `domainNumber` to the PTP domain of the network). With a secondary interface configured, its PHC takes over when the primary one becomes unusable.

## Configuration file

[`config.yaml`](config.yaml) only holds what is needed before the web UI is available:

```yaml
webUi:
  port: 43567          # port of the web UI and REST API
  # bindAddress: 0.0.0.0
telemetry: null        # optional OpenTelemetry export
```

The configuration made in the web UI is stored in the data directory given with `--data-dir`.

## Development

Build and run the application from the repository:

```sh
cargo build -p aes67-rs-jack-vsc
(cd aes67-rs-vsc-web-ui && npm install && npm run build)

AES67_VSC_WEBROOT_PATH=aes67-rs-vsc-web-ui/dist \
  ./target/debug/aes67-rs-jack-vsc --config config.yaml --data-dir data
```

The binary needs the same capabilities as the installed one, see [`debug.sh`](debug.sh). With PipeWire, `pw-jack -p <frames>` runs it with a given period size.

For working on the web UI, `npm run dev` in [`aes67-rs-vsc-web-ui`](aes67-rs-vsc-web-ui) starts a development server that forwards API requests to a running instance on port 43567.

Before submitting changes, run [`check.sh`](check.sh) (formatting, clippy, tests).

## License

[GNU Affero General Public License v3.0](LICENSE) or later.
