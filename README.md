# AES67 VSC

A virtual sound card for Linux that sends and receives [AES67](https://en.wikipedia.org/wiki/AES67) audio over IP, written in Rust. It exposes a fixed set of audio device channels, 64 inputs and 64 outputs by default, and a routing matrix in the web UI patches the channels of senders and receivers to them. The device is either a JACK client or a regular ALSA card provided by a small kernel module (see [Audio backends](#audio-backends)), so any JACK, PipeWire or ALSA application can play to the network or record from it. Everything is configured and monitored in the web UI.

The AES67 implementation itself is a standalone library, `aes67-rs`, that knows nothing about the audio system it is used with. The JACK and ALSA virtual sound cards are applications built on it.

## Features

- **Senders and receivers**: L16 and L24 audio at 44.1, 48 or 96 kHz, with packet times from 125 µs to 4 ms, any number of channels that fit into a packet.
- **Live changes**: destinations, sources, names, channel labels, link and RTP offsets and RTCP of running streams change without interrupting them; senders announce the change with a new SDP version. Only the audio format (and a sender's packet time) is locked while a stream runs.
- **Routing matrix**: senders and receivers are patched to free device channels when they start, and can be repatched in the web UI at any time. Applications connect to the device once and keep their connections while streams come and go.
- **ST 2022-7 redundancy**: streams can be sent and received on two networks at once. A receiver plays whichever copy of a packet arrives first, so it keeps playing without a gap when one network fails.
- **Clock sources**:
  - the PHC (hardware clock) of a network interface, disciplined by [linuxptp](https://linuxptp.sourceforge.net/)'s `ptp4l`, optionally with a second interface's PHC as a fallback. The system clock is never touched.
  - a built-in PTP client (based on [statime](https://github.com/pendulum-project/statime)), for network interfaces without hardware timestamping.
  - the system clock, e.g. when it is already synchronized to PTP by other means.
- **Discovery**: sessions are announced and discovered with SAP and, RAVENNA style, with mDNS and RTSP. Receivers can be created from a discovered session, from an SDP file on an HTTP or RTSP URL or from pasted SDP content.
- **RAVENNA**: the virtual sound card is a RAVENNA node: senders are offered via RTSP and advertised via mDNS, sessions of RAVENNA devices are discovered and followed, and the RAVENNA SDP extensions are sent and understood (see [RAVENNA](#ravenna)).
- **NMOS**: the virtual sound card is an NMOS node with the IS-04 Node API, the IS-05 Connection API, the IS-08 Channel Mapping API and IS-12/BCP-008 status monitoring of every stream, registered with an NMOS registry when there is one, or found by controllers via mDNS without one (see [NMOS](#nmos)).
- **Robust against network changes**: the sound card starts with network cables unplugged, and streams start working as soon as a link comes up.
- **Monitoring**: per-stream status in the web UI: link state per network, lost and late packets, network delay, a histogram of the packet delays in relation to the link offset, transmit timing of senders and the state of the PTP clocks. In ALSA mode also how applications use the card (state, period and buffer size, xruns) and how punctual its ticks are.
- **RTCP** (per stream, on by default for new streams as RAVENNA requires): senders send sender reports and list the receivers that report back, with their packet loss, jitter and round trip time; receivers report their reception and show when a sender ended its stream (RTCP BYE).
- **QoS:** sent RTP packets are marked with a configurable DSCP, AF41 (34) by default as AES67 recommends.
- **C API**: `aes67-rs` can be used from C as a shared library.

## Repository layout

| Crate / directory                                                                          | Purpose                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`aes67-rs`](aes67-rs)                                                                     | The core library: senders, receivers, buffers, clocks (PHC, PTP, system), monitoring. Independent of any audio system.                                                                                               |
| [`aes67-rs-sdp`](aes67-rs-sdp)                                                             | Serialization helpers for session descriptions (SDP).                                                                                                                                                                |
| [`aes67-rs-discovery`](aes67-rs-discovery)                                                 | Session announcement and discovery: SAP, and RAVENNA's RTSP server and client and mDNS advertisement and browsing.                                                                                                   |
| [`aes67-rs-nmos`](aes67-rs-nmos)                                                           | An NMOS node: IS-04 Node API and registration, IS-05 Connection API (RTP), IS-08 Channel Mapping API, IS-12 Control Protocol with BCP-008 receiver and sender monitors, asset tags and group hints (BCP-002), receiver capabilities (BCP-004-01), registry discovery (mDNS and unicast DNS-SD) and mDNS advertisement. Independent of the virtual sound card, which describes itself to it. |
| [`aes67-rs-vsc-management-agent`](aes67-rs-vsc-management-agent)                           | Runs a virtual sound card in-process: its REST API, configuration storage and the state the web UI shows.                                                                                                            |
| [`aes67-rs-vsc-web-ui`](aes67-rs-vsc-web-ui)                                               | The web UI (SolidJS).                                                                                                                                                                                                |
| [`aes67-rs-vsc-io`](aes67-rs-vsc-io)                                                       | The audio engine shared by all audio backends: moves audio between the device channels and the streams according to the routing matrix, in the backend's real-time thread.                                           |
| [`aes67-rs-jack-vsc`](aes67-rs-jack-vsc)                                                   | The JACK virtual sound card application: one JACK client whose ports are the device channels. Works with JACK2 and with PipeWire's JACK implementation.                                                              |
| [`aes67-rs-alsa-vsc`](aes67-rs-alsa-vsc)                                                   | The ALSA virtual sound card application, which drives the card of the kernel module from the PTP clock, and `aes67vsc-tick-test`, a test tool that drives the card without networking.                               |
| [`snd-aes67vsc`](snd-aes67vsc)                                                             | The kernel module that provides the ALSA card (C, GPL-2.0).                                                                                                                                                          |
| [`aes67-rs-c`](aes67-rs-c)                                                                 | C API and headers for `aes67-rs`.                                                                                                                                                                                    |
| [`aes67-rs-license-info`](aes67-rs-license-info)                                           | Build script helper that collects the licences of the crates an application is built from, for the web UI's About page.                                                                                              |
| [`packaging`](packaging)                                                                  | Packages for Linux distributions: Debian packages and AUR.                                                                                                                                                          |
| [`linuxptp`](linuxptp), [`systemd`](systemd), [`udev`](udev), [`wireplumber`](wireplumber) | Configuration files used by the install scripts.                                                                                                                                                                     |

## Requirements

- Linux
- Rust (edition 2024, i.e. Rust 1.85 or newer) and Node.js with npm, to build (not needed with a [release archive](#installing-alsa-mode-from-a-release-archive))
- For JACK mode: JACK2, or PipeWire with its JACK support (`pipewire-jack`)
- For ALSA mode: DKMS and the headers of the running kernel, to build the module (Arch: `dkms linux-headers`, Debian/Ubuntu: `dkms linux-headers-$(uname -r)`)
- For the PHC clock source: a network interface with hardware timestamping (check with `ethtool -T <interface>`) and linuxptp

## Installation

Each mode has its own install script. Only one mode can be installed at a time: each script stops and disables the other mode's service.

Both scripts use `sudo` for the system-wide parts, which they share ([`install-system.sh`](install-system.sh)):

- adding udev rules that give the `ptp` and `audio` groups access to PHC devices, `/dev/cpu_dma_latency` and `/dev/aes67vsc`, and adding the user to both groups,
- installing a `ptp4l@<interface>` systemd service and enabling it for every interface with hardware timestamping.

Log out and back in afterwards for the group changes to take effect, then open <http://localhost:43567>.

### Installing JACK mode

[`install.sh`](install.sh) builds the JACK application and the web UI and installs both for the current user:

```sh
./install.sh
```

It

- installs the binary to `~/.local/bin`, the web UI to `~/.local/share/aes67-jack-vsc/html` and [`config.yaml`](config.yaml) to `~/.config/aes67-jack-vsc`,
- grants the binary the capabilities it needs (binding to privileged ports, real-time scheduling, clock and network administration, locking memory),
- installs and starts the `aes67-jack-vsc` systemd user service.

### Installing ALSA mode

[`install-alsa.sh`](install-alsa.sh) installs ALSA mode system-wide, so that it runs without anyone logged in:

```sh
./install-alsa.sh
```

It

- builds and installs the kernel module with DKMS, which rebuilds it after kernel updates, and loads it (an older version still in use stays loaded until it is unloaded),
- installs the binary to `/usr/local/bin`, the web UI to `/usr/local/share/aes67-alsa-vsc/html` and [`config.yaml`](config.yaml) to `/etc/aes67-alsa-vsc`, unless a configuration is there already,
- installs and starts the `aes67-alsa-vsc` system service ([`systemd/aes67-alsa-vsc.service`](systemd/aes67-alsa-vsc.service)). It runs as the `aes67vsc` system user with the capabilities it needs and keeps its data in `/var/lib/aes67-alsa-vsc`,
- links the [channel groups](#channel-groups)' alias file into `/etc/alsa/conf.d`.
- if PipeWire is installed, configures WirePlumber ([`wireplumber`](wireplumber)) to pass every channel of the card through as it is, instead of treating the first channels as surround speakers and mixing stereo into the center and rear channels. With WirePlumber 0.5 and later, a script creates the card's sink and source and [names their channels](#channel-names); the card has no profiles to choose from then. With 0.4, the card gets the Pro Audio profile. The script restarts WirePlumber for the current user; other users get the change when they next log in.

[`uninstall-alsa.sh`](uninstall-alsa.sh) removes all of that again, but keeps the configuration, the data and the user; with `--purge` it removes those too.

#### Installing ALSA mode from a release archive

The [releases](https://github.com/babymotte/aes67-vsc/releases) contain ALSA mode with the application and the web UI already built, for x86-64 and aarch64. Unpack the `aes67-rs-alsa-vsc-…` archive for your architecture and run the `install-alsa.sh` in it. It does the same as above, but needs neither Rust nor Node.js.

The kernel module is included as source, because a compiled module only works with the exact kernel it was built for. DKMS and the kernel headers are therefore needed here too (see [Requirements](#requirements)).

The binaries need glibc 2.34 or newer (Debian 12, Ubuntu 22.04). On older distributions, install from the repository.

#### Installing ALSA mode on Debian and Ubuntu

The packages are tested on Debian 12 and 13 and Ubuntu 24.04, for `amd64` and `arm64`. Add the apt repository, which also provides updates, and install ALSA mode:

```sh
sudo install -d /etc/apt/keyrings
curl -fsSL https://babymotte.github.io/aes67-vsc/key.asc | sudo tee /etc/apt/keyrings/aes67-vsc.asc >/dev/null
echo "deb [signed-by=/etc/apt/keyrings/aes67-vsc.asc] https://babymotte.github.io/aes67-vsc stable main" | sudo tee /etc/apt/sources.list.d/aes67-vsc.list
sudo apt update
sudo apt install aes67-alsa-vsc
```

Then start it:

```sh
sudo systemctl enable --now aes67-alsa-vsc
sudo systemctl enable --now aes67-ptp4l@<interface>   # PTP, for each audio interface with hardware timestamping
```

New versions are installed by `sudo apt upgrade`. That does not interrupt audio: the old version keeps running until `sudo systemctl restart aes67-alsa-vsc`, which also loads a new kernel module if there is one. `unattended-upgrades` ignores the repository unless it is allowed, e.g. in `/etc/apt/apt.conf.d/52aes67-vsc`:

```
Unattended-Upgrade::Origins-Pattern { "origin=aes67-vsc"; };
```

The kernel module is built for every kernel whose headers are installed. On Raspberry Pi OS (64-bit), the package recommends the headers of all its kernels, including the real-time kernel, so switching kernels needs no further steps. For other kernels, e.g. the real-time kernels of Debian, install the matching headers package as well. If the service does not start and its log says `Module snd-aes67vsc not found`, the headers of the running kernel are probably missing; installing them also builds the module:

```sh
sudo apt install linux-headers-$(uname -r)
sudo systemctl restart aes67-alsa-vsc
```

That package only fits this kernel version. To also get the headers of kernel updates, install the one without a version, e.g. `linux-headers-rpi-v8-rt` for the real-time kernel of Raspberry Pi OS or `linux-headers-rt-arm64` for that of Debian.

Without the repository, download `snd-aes67vsc-dkms_…_all.deb` and the `aes67-alsa-vsc_….deb` for your architecture from the [releases](https://github.com/babymotte/aes67-vsc/releases) and install both with `sudo apt install ./*.deb`.

Installing the packages starts nothing by itself. If ALSA mode was installed with `install-alsa.sh` before, [remove that first](packaging/README.md#switching-from-install-alsash). `sudo apt remove aes67-alsa-vsc snd-aes67vsc-dkms` removes the packages again; `apt purge` also deletes the configuration and data.

#### Secure Boot

With Secure Boot enabled, the kernel only loads modules signed with a key the machine trusts. DKMS signs the module with a key of its own, which has to be enrolled once: run `sudo mokutil --import <key>`, choose a password, reboot and confirm the enrolment in the screen that appears. The key is usually `/var/lib/dkms/mok.pub`, on Ubuntu `/var/lib/shim-signed/mok/MOK.der`. If the key is not enrolled, `modprobe` fails with "Key was rejected by service"; load the module with `sudo modprobe snd-aes67vsc` after enrolling it, or run `install-alsa.sh` again.

## Usage

Everything is configured in the web UI:

1. **Config**: choose the number of device inputs and outputs, the sample rate, the network interface(s) for audio (a secondary one enables ST 2022-7 redundancy) and the clock source, then start the virtual sound card. In JACK mode the device channels appear as the ports `capture_1` … `capture_N` (audio from the network) and `playback_1` … `playback_M` (audio to the network) of the JACK client `aes67-jack-vsc`; in ALSA mode they are the capture and playback channels of the card `hw:AES67`.
2. **Senders**: add a sender, set its channel count, bit depth, packet time and destination, and start it. Its channels are patched to the first free block of device outputs.
3. **Receivers**: add a receiver from a discovered session, from SDP or with a blank configuration, and start it. Its channels are patched to the first free block of device inputs.
4. **Routing**: shows which stream channel is patched to which device channel; click a crosspoint to change it. A device input takes at most one receiver channel, a sender channel at most one device output; nothing is mixed. Device inputs without a source are silent.
5. **Clock** and **Overview** show the state of the PTP clock and of all streams.

Senders and receivers that were running are started again with the virtual sound card.

### Channel names

Applications see patched device channels under the name of the sender or receiver and the label of its channel: if the channels `Left` and `Right` of the sender `Laptop` take the device outputs 1 and 2, these are called `playback_1 Laptop - Left` and `playback_2 Laptop - Right`. Channels that are not patched are just called `playback_3` etc.; the numbers keep the channels in order in applications that sort them by name. Colons in names are left out, because applications cut port names there. An output feeding several senders has all their names. The names are edited where they come from, in the senders' and receivers' configuration.

- **JACK mode**: the ports themselves are renamed as soon as the routing or a label changes. Existing connections stay, and the VSC restores its saved connections whatever the ports are called. Other applications that save connections by port name lose them when the name changes.
- **ALSA mode with PipeWire**: the ports have no `playback_` or `capture_` in front, e.g. `1 Laptop - Left`; the two directions are the devices `AES67 VSC Out` and `AES67 VSC In`. This needs WirePlumber 0.5 or later and the files `install-alsa.sh` installs. PipeWire has to open the card again to change them, which interrupts audio and drops connections made by hand. New names are therefore applied by themselves only while no application (including PipeWire) has the card's inputs or outputs open; otherwise the web UI shows that the names are outdated and offers to apply them. Only the direction whose names changed is interrupted, the network streams keep running.
- **ALSA mode without PipeWire**: ALSA has no names for the channels of a device, but the descriptions of the [channel groups](#channel-groups)' devices contain those of the streams' channels, e.g. in `aplay -L`.

### Link offset

The link offset of a receiver is the time from when audio was sampled at the sender to when it is played out. It has to cover the sender's latency, the network delay and the receiver's own processing: with JACK, at least twice the JACK period plus the packet delay; in ALSA mode, at least one tick (1 ms by default) plus the packet delay and a margin for ticks that come late, independent of the buffer size applications choose. Single packets may be delayed far more than the others, so measure for a while before lowering it.

The **Packet delay** chart in a receiver's status shows how many packets arrived with which delay (from the time their first frame was sampled to their arrival; of redundant streams, the copy that arrives first), in relation to the link offset. Its scale is logarithmic, so that a single late packet is visible next to millions. **Reset** starts a new measurement in the browser it is pressed in, e.g. after changing the link offset. The link offset must be above all bars; with JACK, by at least twice the JACK period. If it is too small, the receiver's status says so, and which link offset would have been enough.

The other way round, in ALSA mode the card stamps outgoing audio a send delay ahead (one to three ticks, two by default, set on the **Config → VSC** page), so its senders send each packet on time even though a tick hands them a whole tick of audio at once, and even if a tick comes a little late. Devices receiving the VSC's streams therefore only need a link offset for the packet time and the network, whatever the tick; applications see the send delay as playback latency. A sender's transmit delay shows how late its packets actually left.

### Clock source: PHC

In PHC mode the media clock follows the PHC of the audio network interface. `ptp4l` must run on that interface and offer its read-only management socket at `/run/ptp4lro-<interface>`, as the installed `ptp4l@<interface>` service does (see [`systemd/ptp4l@.service`](systemd/ptp4l@.service) and [`linuxptp/ptp4l-aes67-vsc.conf`](linuxptp/ptp4l-aes67-vsc.conf); set `domainNumber` to the PTP domain of the network). With a secondary interface configured, its PHC takes over when the primary one becomes unusable.

### NMOS

The virtual sound card can be published as an [AMWA NMOS](https://specs.amwa.tv/nmos/) node, in JACK and ALSA mode, so that broadcast controllers find it and connect its streams. It is switched on and configured on the **Config → NMOS** page; changes apply right away, also while the VSC runs.

- **Registry** (IS-04 registered operation): the node looks for Registration APIs (`_nmos-register._tcp`, `api_proto=http`, `api_auth=false`, `api_ver` with `v1.3`) via mDNS on the chosen interfaces and via unicast DNS-SD in the system's DNS domain and search domains (`/etc/resolv.conf`), or in the **DNS-SD domain** set on the NMOS page. A **Registry URL** set there (e.g. `http://registry.example:8010`) is used instead of discovery. The node registers with the registry of the best (lowest) `pri`, picking at random among equals; it keeps the registration alive with heartbeats every 5 s and registers changes as they happen. When the registry fails, the node moves to the next one, with a heartbeat only if the new one already has its registration. It moves to a registry with a better priority that turns up later. The NMOS page shows the registry in use and all registries found.
- **Peer-to-peer** when no usable registry is found: the node advertises itself as `_nmos-node._tcp` via mDNS on the chosen interfaces (the audio interfaces by default), and keeps looking for registries, with growing pauses up to a minute. While registered it does not advertise itself.
- **IS-04 v1.3** Node API at `http://<address>:<web UI port>/x-nmos/node/v1.3/`: one device; for every configured sender a source, a flow and a sender; every configured receiver is a receiver, also while it is stopped. The node's clock is the reference clock the senders announce in their SDP: the PTP grandmaster, or a traceable PTP clock (e.g. with the system clock as the clock source).
- **IS-05 v1.1** Connection API at `/x-nmos/connection/v1.1/`, for the RTP transport with one leg per audio interface (two for ST 2022-7). Immediate and scheduled activations are supported, single and bulk. Activations scheduled for the same time are carried out together, so the streams switch within milliseconds of each other (up to about 100 ms for receivers that receive no packets and senders without audio), shortly after the requested time. Activating a receiver configures it from the staged SDP (`transport_file`) and transport parameters, and starts it (`master_enable: true`) or stops it; its name and link offset are kept. Activating a sender sets its destinations (`auto` keeps the current ones or picks a free multicast address) and starts or stops it. A running stream takes on the new setup without interruption. The exception is a receiver whose new session description has a different audio format (channel count or bit depth): it is restarted, which interrupts its audio briefly. Starting a stream needs the VSC to be running; otherwise the activation fails.
- **IS-08 v1.0** Channel Mapping API at `/x-nmos/channelmapping/v1.0/`: controls the same routing as the **Routing** page, and shows changes made there. Seen from the routing matrix, its inputs are the device outputs (`device-outputs`) and every receiver (`receiver-<id>`), its outputs are the device inputs (`device-inputs`) and every sender (`sender-<id>`). Receivers can only be mapped to the device, and only the device to senders; channels can be mapped in any order and left silent. Immediate and scheduled activations are supported; scheduled ones can be cancelled and don't survive a restart. The routing can be changed while streams or the VSC are stopped. Streams without any routing are still patched to free device channels when they start, except senders that were routed before.
- **IS-12 v1.0** Control Protocol at `ws://<address>:<web UI port>/x-nmos/ncp/v1.0`, with an MS-05-02 device model: a device manager, a class manager, and the blocks `receivers` and `senders` with one status monitor per configured stream (`receiver-<id>`, `sender-<id>`). A monitor's touchpoint names the IS-04 receiver or sender it belongs to. Controllers can subscribe to changes. What they set (user labels, `statusReportingDelay`, `autoResetCountersAndMessages`) is stored with the configuration and survives a restart.
- **BCP-008-01** receiver and **BCP-008-02** sender monitoring. While a stream is active its monitor reports four statuses, each with a message and a transition counter, and the worst of them as the overall status:
  - _link_: whether the stream's network interfaces are up; partially healthy when one of two is down.
  - _connection_ (receivers): unhealthy when packets are lost or late for playout or none arrive; partially healthy when only one of two networks has the problem, as the other one covers it. _Transmission_ (senders): whether the packets get out on each network. The lost, late and transmission error counters list the numbers.
  - _external synchronization_: in PHC mode, whether the clock is locked to a PTP grandmaster, with the grandmaster and the interface as the source. It is `NotUsed` when the VSC runs on the system clock, and when `ptp4l` is itself the grandmaster. When `ptp4l` cannot be queried, the status is partially healthy. A change of the grandmaster or of the interface is reported as partially healthy for the reporting delay.
  - _stream_ (receivers): whether the packets received are valid and are played. _Essence_ (senders): whether audio arrives from the application side on time.

  A status gets worse at once, but better only after it has stayed better for the `statusReportingDelay` (3 s by default, 0 to 60 s).
- **BCP-002-02** asset tags on the node and the device: manufacturer `bbmsoft`, product `AES67-VSC`, the node id as the instance identifier, and the device's function `Virtual Sound Card`.
- **BCP-002-01** group hints: all streams are in the natural group `AES67-VSC`, as `Sender 01`, `Receiver 01` and so on. A stream keeps its number for good, since group hints must not change: renaming the stream has no effect on it, and the numbers of deleted streams are not used again.
- **BCP-004-01** receiver capabilities: L16 and L24 with 1 to 512 channels, at the sample rate of the VSC, with packets no longer than the receiver's link offset (longer ones would arrive after their playout time). Controllers can use them to offer only senders that work. They are not enforced when a receiver is activated.
- Resource ids are derived from a random seed kept in the data directory, so they stay the same across restarts.
- [`nmos-monitor.py`](nmos-monitor.py) logs every status change and all packet errors of the monitors with timestamps, e.g. to see how the VSC reacts to an unplugged cable or a new grandmaster: `./nmos-monitor.py [<address>:<web UI port>] [--log <file>]`. It needs nothing but Python 3.
- The [AMWA NMOS Testing Tool](https://github.com/AMWA-TV/nmos-testing) suites IS-04-01 (including registration), IS-05-01, IS-05-02, IS-08-01, IS-08-02, IS-12-01, BCP-008-01-01 and BCP-008-02-01 run without failures. Tests of optional features not offered (IS-04 basic connection management via `/target`, the IS-14 datatypes) are reported as not implemented, and some BCP-008 behaviour, such as a change of the synchronization source, can only be checked by hand.

Limitations: senders send from an ephemeral UDP port, so their `source_port` is reported as 5004, the value IS-05 gives `auto`. A receiver without a `source_ip`, from the SDP or the transport parameters, accepts any sender (origin IP `0.0.0.0` in the web UI), but only one at a time: the first one it receives, until that stream stops. FEC and RTCP transport parameters are not offered. Registries are only used over HTTP without authorization (no BCP-003 / IS-10). In JACK mode a stream only works at the JACK server's sample rate; an activation does not change that rate.

The mDNS responder runs inside the VSC, next to Avahi if that runs too. It announces a host name of its own (`<hostname>-nmos.local`) so the two never claim the same records, and only uses the chosen interfaces. Avahi and the VSC both answer multicast queries, which is how controllers look for nodes.

### RAVENNA

The virtual sound card takes part in [RAVENNA](https://www.ravenna-network.com/) as its _Operating Principles_ describe, in JACK and ALSA mode. It is on by default and configured on the **Config → RAVENNA** page; changes apply right away.

- **RTSP**: running senders are offered by an RTSP server (port 9090 by default) at `rtsp://<address>:<port>/by-name/<sender name>` and `/by-id/<session id>`. A client asks with `DESCRIBE` and keeps the connection; when the sender changes, its new SDP is pushed with `ANNOUNCE`. A session that does not exist yet is answered with `404`, and announced once it does. Players can also open these URLs: `SETUP` of a track answers with the stream's multicast group and port (each leg of a redundant stream is one track), and `PLAY`/`PAUSE`/`TEARDOWN` are acknowledged; the stream itself is sent regardless. Unicast `SETUP` is not offered, a stream sent to a fixed unicast address is answered with `461`. To listen: `vlc rtsp://<address>:9090/by-name/<sender name>`, or `ffplay -rtsp_transport udp_multicast rtsp://…` (ffmpeg asks for unicast unless told otherwise).
- **mDNS advertisement** on the audio interfaces: the node's RTSP and HTTP (web UI) services under its vendor node ID (`bbmsoft AES67-VSC <hostname> <machine id>`, with the `_ravenna` subtype) and under its node name (the NMOS label or the host name unless set); each running sender as `<sender name>._rtsp._tcp` with the `_ravenna_session` subtype. Session names must be unique on the network: a name another device already uses is shown on the RAVENNA page and advertised with a suffix until it is changed.
- **Discovery**: sessions advertised as `_ravenna_session` by other devices are retrieved via RTSP, kept up to date with the changes their devices announce, and listed next to the ones discovered with SAP. A receiver can also be created from the RTSP URL of a session.
- **SDP**: senders add `a=clock-domain:PTPv2 <domain>`, `a=sync-time` and `a=framecount` to their session descriptions. Receivers accept session descriptions of older RAVENNA devices that only give `framecount` (no `ptime`), `sync-time` (no `mediaclk`) or `clock-domain` (no `ts-refclk`), and refuse streams with an `a=clock-deviation` other than 1/1 (pull-up/pull-down).
- **Packet sizes**: receivers accept any number of frames per packet, also changing during a stream or alternating (e.g. 44 and 45 frames for 1 ms at 44.1 kHz).

Not supported: the AM824 (AES3 transparent) payload format and pull-up/pull-down clocks. Like the NMOS one, the mDNS responder runs inside the VSC with a host name of its own (`<hostname>-ravenna.local`), only on the audio interfaces and only with IPv4.

## Audio backends

The management agent, the routing matrix and the web UI are the same for every backend; a backend only provides the audio device and calls the audio engine ([`aes67-rs-vsc-io`](aes67-rs-vsc-io)) from its real-time thread once per period. Each backend is its own binary, and only one of them runs at a time.

- **JACK** ([`aes67-rs-jack-vsc`](aes67-rs-jack-vsc)), available now: the device is a JACK client. It runs entirely in userspace and needs no kernel module, so it is the easiest way to get started and works wherever JACK2 or PipeWire run. The media clock follows PTP by adjusting the timestamps of JACK periods ("slewing"), so the JACK graph itself may run from any clock, including a soundcard's.
- **ALSA** ([`aes67-rs-alsa-vsc`](aes67-rs-alsa-vsc)): the device is a regular ALSA card (`hw:AES67`), provided by a small kernel module that lives in this repository. Applications, PipeWire, PulseAudio and JACK all see an ordinary sound card, with no wrapper or JACK server needed. The kernel module contains no networking and no clock: the virtual sound card process opens `/dev/aes67vsc`, which creates the card, shares the audio ring buffers with it through `mmap`, and advances them in PTP-timed ticks (1 ms by default). Closing the device removes the card again, so a crashed process never leaves a card behind. Because the card's position is derived from the PTP clock rather than counted, the card runs exactly at the network's sample rate and needs no drift compensation; applications see it as a sound card whose clock is PTP. Channel groups configured in the web UI (stereo pairs by default) are offered to applications as ALSA devices of their own, so that several applications can use the card at once.

### ALSA mode

[`install-alsa.sh`](install-alsa.sh) installs everything ALSA mode needs (see [Installing ALSA mode](#installing-alsa-mode)). To run it from the repository instead, build and load the kernel module as described in [`snd-aes67vsc`](snd-aes67vsc), and give the `audio` group access to `/dev/aes67vsc` with [`udev/99-aes67vsc.rules`](udev/99-aes67vsc.rules). Then run `aes67-rs-alsa-vsc` instead of `aes67-rs-jack-vsc`, with the same arguments (see [Development](#development)). Starting the virtual sound card in the web UI creates the card with the configured channels and sample rate; stopping it removes the card.

The card offers 32 bit samples (`S32_LE`), interleaved, at the configured sample rate only, with mmap support. The buffer is always the card's ring (128 ms by default); applications choose the period size, in whole ticks. The card moves on in ticks, so latency between an application and the network is set by the application's period and the tick, not by a server's period. The ticks come from a real-time thread, so give the binary the capability to use real-time scheduling (`CAP_SYS_NICE`) or an `rtprio` limit; without it, ticks may come late under load. The process also keeps its memory from being evicted when the system runs low on it, which needs `CAP_IPC_LOCK` or an unlimited `memlock` limit; the installed service is permitted both. If the process stalls for longer than the ring, running streams get an xrun and continue.

The tick (1 ms by default) and the send delay (see [Link offset](#link-offset)) are set on the **Config → VSC** page, which also shows how many ticks came late; they apply when the VSC starts. Late ticks do no harm as long as they are late by less than the send delay minus one tick. How late a machine wakes real-time threads can be measured with `cyclictest` (from `rt-tests`), e.g. `sudo cyclictest -m -p 99 -i 1000 -t -a -d 0 -D 5m -q`: choose a send delay that covers its maximum. The card's name and buffer are set in the `alsa` section of the [configuration file](#configuration-file).

#### Channel groups

`hw:AES67` is one device with all channels, which one application at a time can open. So that several applications can share the card, each group of channels configured on the **Config → Channel groups** page is offered as an ALSA device of its own, e.g. `aes67_out_1_2` for device outputs 1 and 2 or `aes67_in_3` for input 3. `aplay -L` lists them with the groups' names. They accept any sample format, rate and channel count, and any number of applications can use them at once, each its own groups. The default groups are stereo pairs of all channels.

The virtual sound card writes these devices to `alsa-aliases.conf` in its data directory (or to the `aliasFile` of the configuration file). alsa-lib reads it through a link that root creates once. `install-alsa.sh` creates it for the installed service; otherwise the log shows the command:

```sh
sudo ln -s <data-dir>/alsa-aliases.conf /etc/alsa/conf.d/50-aes67vsc.conf
```

There is one link for the whole system: with ALSA mode installed as a service, it points to the service's file, and the devices of an instance run from the repository are not listed. Point the link to that instance's file with `sudo ln -sfn` to use them.

Changed groups apply to devices that applications open afterwards. While the card is stopped, the file holds only a comment. Never delete the file while the link exists: alsa-lib fails for every application if the link points nowhere.

When PipeWire uses the card (e.g. with its "Pro Audio" profile), the group devices cannot open it; split the channels in PipeWire instead.

## Comparison with Merging's RAVENNA ALSA driver

[Merging Technologies' RAVENNA/AES67 ALSA driver](https://bitbucket.org/MergingTechnologies/ravenna-alsa-lkm) is the best-known other way to get AES67 into ALSA on Linux. It is a kernel module (GPLv2, about 20,000 lines of C) controlled by a userspace daemon, the "Butler", which Merging ships as a closed-source x86-64 binary under its own EULA; the open-source [AES67 Linux daemon](https://github.com/bondagit/aes67-linux-daemon) can replace the Butler. The two projects divide the work between kernel and userspace very differently:

|                              | AES67 VSC (ALSA mode)                                                                                                                | Merging RAVENNA ALSA driver                                                                                           |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------- |
| RTP send/receive             | Userspace (Rust), ordinary UDP sockets                                                                                               | Kernel: a netfilter hook takes RTP packets at `PRE_ROUTING` before the IP stack, and packets are sent from the kernel |
| PTP                          | Userspace: `ptp4l` disciplines the network interface's hardware clock (PHC); alternatively a built-in PTP client or the system clock | A PTP slave inside the kernel module, with software timestamps                                                        |
| Audio clock / period timing  | Userspace thread, woken by PTP time, drives the card with ticks                                                                      | `hrtimer` in the kernel                                                                                               |
| Kernel ↔ userspace interface | A character device: `ioctl`s to create and drive the card, shared `mmap` buffers                                                     | Netlink messages between the module and the daemon                                                                    |
| Kernel module size           | Small: the ALSA card, its buffers and the character device                                                                           | Large: packet handling, RTP streams and PTP in kernel code                                                            |
| Stream management            | Web UI and REST API of the management agent, SAP and RAVENNA (mDNS, RTSP) discovery, NMOS IS-04/IS-05/IS-08/IS-12 (registry or peer-to-peer)     | Butler web UI, RAVENNA/AES67 sessions, mDNS (RAVENNA) and SAP                                                         |
| Channels                     | Configurable (64/64 by default), streams patched to channels with a routing matrix                                                   | Up to 64 I/O, the public build is limited to 8 I/O without Merging hardware on the network                            |
| Formats                      | L16/L24 at 44.1, 48 and 96 kHz                                                                                                       | PCM up to 384 kHz, DSD 64/128/256 (playback)                                                                          |
| Redundancy                   | ST 2022-7 on two networks                                                                                                            | ST 2022-7 on two networks (in the kernel module)                                                                      |
| Without the kernel module    | Runs in userspace with JACK                                                                                                          | —                                                                                                                     |
| Licence                      | AGPL-3.0; kernel module GPL-2.0                                                                                                      | Kernel module GPLv2; Butler closed source                                                                             |

**Advantages of moving the network and clock into userspace (this project)**

- Robustness: a bug in packet parsing, PTP or stream management crashes a process, which can be restarted, instead of the kernel. Packets from the network, which an attacker may control, are never parsed in kernel code.
- Precise clocks: hardware timestamps of the network interface via `ptp4l` are typically sub-microsecond, where software timestamps in the kernel are subject to interrupt and scheduling jitter.
- Maintenance: the kernel module is small and only uses the stable parts of the ALSA and character device APIs, so it is easy to keep building against new kernels, and everything else can be developed, tested and debugged like any other program.
- Flexibility: the same engine works with JACK without any kernel module, and features like redundancy, RTCP and monitoring are written in Rust instead of kernel C.
- Fully open source, with no channel limit.

**Advantages of Merging's in-kernel design**

- Lower and steadier latency: packets are handled in the kernel's receive path without a context switch, and the period timer is a kernel `hrtimer` that does not depend on a userspace thread being scheduled in time. The VSC needs a real-time thread (and ideally a PREEMPT_RT or low-latency kernel) to keep up its ticks.
- Fewer copies: audio goes from the packet into the ALSA buffer in one step, while the VSC copies it from the socket into userspace and then into the shared buffer.
- Wider format support: up to 384 kHz and native DSD, which the VSC does not support.
- Maturity: years of use in production with Merging's own hardware and RAVENNA certification; RAVENNA features the VSC lacks, such as the AM824 format and unicast RTSP sessions.

## Configuration file

[`config.yaml`](config.yaml) only holds what is needed before the web UI is available:

```yaml
webUi:
  port: 43567 # port of the web UI and REST API
  # bindAddress: 0.0.0.0
telemetry: null # optional OpenTelemetry export
alsa: # ALSA mode only, all optional
  cardId: AES67 # the card's ALSA id, as in hw:AES67
  cardName: AES67 VSC # the card's name shown to users
  ringMillis: 128 # the card's buffer
  # aliasFile: …       # where the channel groups are written, default <data-dir>/alsa-aliases.conf
```

The configuration made in the web UI is stored in the data directory given with `--data-dir`.

## Development

Build and run the application from the repository:

```sh
cargo build -p aes67-rs-jack-vsc   # or -p aes67-rs-alsa-vsc
(cd aes67-rs-vsc-web-ui && npm install && npm run build)

AES67_VSC_WEBROOT_PATH=aes67-rs-vsc-web-ui/dist \
  ./target/debug/aes67-rs-jack-vsc --config config.yaml --data-dir data
```

The ALSA binary, `aes67-rs-alsa-vsc`, takes the same arguments.

The binary needs the same capabilities as the installed one, see [`debug-jack.sh`](debug-jack.sh) and [`debug-alsa.sh`](debug-alsa.sh). With PipeWire, `pw-jack -p <frames>` runs it with a given period size.

For an embedded target, build the ALSA binary with its Rust target and a matching linker (e.g. `cargo build --release -p aes67-rs-alsa-vsc --target aarch64-unknown-linux-gnu`, with `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc`), and the kernel module against the target's kernel as described in [`snd-aes67vsc`](snd-aes67vsc#cross-building). The web UI is the same for every target.

For working on the web UI, `npm run dev` in [`aes67-rs-vsc-web-ui`](aes67-rs-vsc-web-ui) starts a development server that forwards API requests to a running instance on port 43567.

Before submitting changes, run [`check.sh`](check.sh) (formatting, clippy, tests).

## License

[GNU Affero General Public License v3.0](LICENSE) or later, except for the kernel module in [`snd-aes67vsc`](snd-aes67vsc), which is licensed under the [GNU General Public License v2.0](snd-aes67vsc/LICENSE) only. Its interface header, `aes67vsc_uapi.h`, may alternatively be used under the MIT license.
