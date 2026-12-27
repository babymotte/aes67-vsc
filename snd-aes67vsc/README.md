# snd-aes67vsc

A Linux kernel module that provides the AES67 virtual sound card as a regular ALSA card. It contains
no networking and no clock: the virtual sound card process opens `/dev/aes67vsc`, creates the card,
shares its audio buffers through `mmap` and advances it in ticks timed by its PTP media clock. The
card disappears when that process closes the device, exits or crashes.

The interface is defined in [`aes67vsc_uapi.h`](aes67vsc_uapi.h); the Rust side is
[`aes67-rs-alsa-vsc/src/kernel.rs`](../aes67-rs-alsa-vsc/src/kernel.rs).


## Installing

[`install-alsa.sh`](../install-alsa.sh) installs the module with DKMS, together with the virtual
sound card. DKMS builds it for the running kernel and again after every kernel update. To install
only the module the same way:

```sh
sudo mkdir -p /usr/src/snd-aes67vsc-0.3.0
sudo cp aes67vsc.c aes67vsc_uapi.h Kbuild Makefile dkms.conf /usr/src/snd-aes67vsc-0.3.0/
sudo dkms install snd-aes67vsc/0.3.0
sudo modprobe snd-aes67vsc
```

`PACKAGE_VERSION` in [`dkms.conf`](dkms.conf) must match `MODULE_VERSION` in `aes67vsc.c`.

CI builds the module with DKMS against the kernels of several distributions
([`check-dkms.sh`](check-dkms.sh)), to notice changes of the kernel's API early.

## Building and loading for development

Needs the headers of the running kernel (`linux-headers` on Arch, `linux-headers-$(uname -r)` on
Debian/Ubuntu):

```sh
make
sudo insmod snd-aes67vsc.ko          # needs snd-pcm loaded: sudo modprobe snd-pcm
```

To let members of the `audio` group create cards without root, install the udev rule before
loading the module:

```sh
sudo cp ../udev/99-aes67vsc.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules
```

`sudo rmmod snd_aes67vsc` unloads it again; that fails while a card exists.

### Cross-building

For another architecture, point `KDIR` at the target kernel's build tree (configured and prepared
with `make modules_prepare`) and pass the kernel's usual cross-build variables:

```sh
make KDIR=/path/to/target/linux ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-
```

The interface uses the generic ioctl encoding of x86, arm, arm64 and riscv; the Rust side assumes
it too.

## Testing without the network

`aes67vsc-tick-test` creates a card and drives it from `CLOCK_MONOTONIC`. It writes a sine into
every capture channel (1 kHz on channel 1, 2 kHz on channel 2, …) and prints the level of what
applications play:

```sh
cargo run --release -p aes67-rs-alsa-vsc --bin aes67vsc-tick-test -- --capture 8 --playback 8

arecord -D hw:AES67 -f S32_LE -r 48000 -c 8 -d 5 test.wav
aplay -D hw:AES67 test.wav
```

The card only accepts its own format, rate and channel count (`S32_LE`, interleaved); `plughw:AES67`
converts for other applications. PipeWire and PulseAudio pick the card up like any other.

## Design

- One vmalloc area per card holds the control page and both rings; ALSA applications map the same
  memory (`mmap`) or copy from and to it (`read`/`write`). The area is reference-counted by the card
  and by the file that created it, and a mapping keeps its file open, so it is freed only after
  every mapping is gone.
- The PCM position moves only on a tick. A stream that starts between two ticks starts at the last
  tick; if the process did not see the start yet when it ticks (it passes the sequence number of the
  state it saw), the stream starts at that tick instead, so no frames are skipped.
- Closing the device disconnects the card (`snd_card_free_when_closed`), like unplugging a USB
  card: applications get `ENODEV` and the card is freed when they close it.
- The control page shows the process what applications do: state, period and buffer size, the
  number of opens and xruns per direction, behind a sequence counter.
- A tick whose frame went backwards or moved on by more than the ring (the media clock stepped, or
  the process stalled) stops running streams with an xrun; applications recover as from any xrun.
  Applications wait up to 2 s for the card to move before they give up with `EIO`, instead of
  ALSA's default of 1.1 buffers, so that a stall ends in an xrun.
- Each tick carries the `CLOCK_MONOTONIC` time of its frame, derived from the PTP media clock. The
  PCM reports it as a synchronized link timestamp (`SND_PCM_AUDIO_TSTAMP_TYPE_LINK_SYNCHRONIZED`),
  and the capture delay includes the time since the last tick, so `snd_pcm_delay()` moves smoothly
  between ticks.
- The process sends frame `f` of the playback ring with media time `f + playback_delay_frames`
  (from the card configuration), so its packets leave on time although a tick hands over a whole
  tick of frames. The card reports that as playback delay, minus the time since the last tick, and
  link timestamps requested with `report_delay` subtract it. Modules before 0.3.0 ignore the field.
