# Design: macOS support with a Core Audio VSC backend

Status: proposed, not started.

## Goal

Run the AES67 virtual sound card on macOS. JACK and ALSA stay Linux-only. A third backend exposes
the card as a Core Audio device that any macOS application can use.

## Approach

The ALSA backend's design carries over almost 1:1. [snd-aes67vsc](../../snd-aes67vsc/) is a simple
card with no networking and no clock, and the daemon drives it on PTP time through shared rings. On
macOS, an AudioServerPlugIn (HAL driver) loaded by `coreaudiod` takes the kernel module's place:

| ALSA backend | Core Audio backend |
|---|---|
| `snd-aes67vsc` kernel module (C) | `AES67VSC.driver` AudioServerPlugIn running in coreaudiod (C, based on Apple's NullAudio sample) |
| `/dev/aes67vsc` + `mmap` rings | XPC Mach service + shared-memory rings (`xpc_shmem`) |
| tick ioctl advances the card | the daemon publishes an anchor (sample time ↔ `mach_absolute_time`) plus a rate; the plugin's `GetZeroTimeStamp` reads it |
| the card vanishes when the process exits | the plugin removes the device when the XPC connection drops |

The card therefore runs exactly on PTP time, and Core Audio's timestamps follow it. It needs no
drift compensation in the plugin.

### Decisions

- The HAL plugin is written in **C**. It stays simple (rings, timestamps, device lifecycle) and all
  logic lives in the Rust daemon, as with `snd-aes67vsc`.
- The macOS clock is **statime software PTP only**. macOS exposes no PHC and has no linuxptp, so the
  PHC and System clock modes are not available there. Software timestamps will probably give tens
  of µs of jitter, which is accepted.

## Work items

### 1. Core crate portability (`aes67-rs`), behind `cfg(target_os)`

- [time/phc.rs](../../aes67-rs/src/time/phc.rs), [time/ptp4l.rs](../../aes67-rs/src/time/ptp4l.rs),
  `ClockMode::Phc`/`PhcNic` and `ClockMode::System` (it needs `CLOCK_TAI`) become Linux-only.
- [nic.rs](../../aes67-rs/src/nic.rs): `phc_device_for_interface` returns `None`. `link_up` reads
  sysfs today; on macOS it uses `getifaddrs` and `IFF_RUNNING`.
- [socket.rs](../../aes67-rs/src/socket.rs): `set_multicast_if_by_index_v4` uses `ip_mreqn`, which
  is Linux-only. On macOS, use socket2's `set_multicast_if_v4` with the interface's IPv4 address.
- [utils.rs](../../aes67-rs/src/utils.rs): `sleep_precise` (`clock_nanosleep`) becomes
  `mach_wait_until`, `prevent_deep_c_state` becomes a no-op, and `set_realtime_priority` uses the
  Mach `THREAD_TIME_CONSTRAINT_POLICY`.
- `monotonic_time`: `CLOCK_MONOTONIC` exists on macOS. Check that `clock_steering::unix` builds
  there; its many Linux gates suggest only part of it does.
- `statime` feature: `statime-linux` is Linux-only. Write a macOS variant of
  [statime_linux.rs](../../aes67-rs/src/time/statime/statime_linux.rs) from:
  - the `statime` core crate,
  - `timestamped-socket`, which already has software-timestamp paths for macOS,
  - an overlay clock based on `mach_absolute_time` instead of `LinuxClock::CLOCK_TAI`.

  Keep ports 319/320 (since 10.14, macOS needs no root to bind them). **This is the largest change
  in the core crate.**
- The core crate stays backend-agnostic: no Core Audio, JACK or ALSA names in it, not even in
  comments.

### 2. Management agent and other crates

- [netinf_watcher.rs](../../aes67-rs-vsc-management-agent/src/netinf_watcher.rs): replace the
  `SIOCETHTOOL` link checks with a macOS equivalent (`SIOCGIFMEDIA` or `getifaddrs`).
- [lib.rs](../../aes67-rs-vsc-management-agent/src/lib.rs), where `PtpMode` maps to `ClockMode`:
  gate the PHC and System modes. Report the available modes so the web UI hides PHC on macOS.
- Leave `ptp4l-wrapper`, `aes67-rs-jack-vsc` and `aes67-rs-alsa-vsc` out of macOS builds (with
  `cfg` or target-specific workspace handling).
- pnet, mdns-sd, worterbuch/sqlite, axum and the NMOS crates need no platform work.

### 3. New crate `aes67-rs-coreaudio-vsc` (daemon)

- Modeled on [aes67-rs-alsa-vsc](../../aes67-rs-alsa-vsc/src/): `main.rs`, `config.rs`, a
  `device.rs` that implements `aes67_rs_vsc_io::handler::Backend`, and a `plugin.rs` for IPC (the
  counterpart of [kernel.rs](../../aes67-rs-alsa-vsc/src/kernel.rs)).
- Reuse `EngineRt::capture`/`playback`, `DeviceInputs`/`DeviceOutputs`, `RepeatedErrorLog`,
  `DeviceMonitor`, and the tick loop of the ALSA [device.rs](../../aes67-rs-alsa-vsc/src/device.rs).
  Media frame `f` of the capture ring holds what receivers play out at media time `f`. Frame `f`
  of the playback ring is sent at media time `f` plus the send delay.
- On each tick, the daemon moves frames between the engine and the shared f32 rings and updates the
  clock anchor in shared memory, under a seqlock.
- It runs as a launchd LaunchDaemon that declares `MachServices`.

### 4. HAL plugin `coreaudio-plugin/` (C)

- A shared header `aes67vsc_shm.h` defines the ring layout, channel count, sample rate, anchor
  seqlock and device names. It is the counterpart of `aes67vsc_uapi.h`.
- `AudioServerPlugIn_MachServices` in Info.plist lets the sandboxed coreaudiod look up the daemon.
  The device is added on connect and removed on disconnect, with a `kAudioPlugInPropertyDeviceList`
  change notification.
- `GetZeroTimeStamp` is computed from the anchor. `DoIOOperation` copies between the HAL buffers and
  the rings, indexed by sample time modulo ring size. The IO path has no allocation, no locks and
  no IPC.
- The daemon sets a single sample rate. The default is 64 inputs and 64 outputs, as for ALSA.

### 5. Packaging

- Build with Xcode/clang, sign with a Developer ID and notarize.
- Ship a `.pkg` that installs to `/Library/Audio/Plug-Ins/HAL` and `/Library/LaunchDaemons`, then
  restarts coreaudiod.
- Add macOS sections to the README and the install scripts.

## Rough effort

| Item | Effort |
|---|---|
| Core `cfg` work | small to medium |
| statime clock on macOS | medium to large |
| Daemon crate | medium (mostly reused from ALSA) |
| C plugin | medium (most of NullAudio carries over) |
| Packaging and signing | small, but fiddly |

## Verification

- `cargo build` and `cargo test` pass on macOS for `aes67-rs`, the agent and the new crate, and the
  Linux build stays green (`check.sh`).
- The plugin loads (`log stream --predicate 'process == "coreaudiod"'`). The device appears in
  Audio MIDI Setup only while the daemon runs.
- The statime overlay clock locks to a grandmaster. Watch its offset and jitter in the web UI.
- Interop with a RAVENNA/AES67 device: receive its stream in Logic or QuickTime, send from the Mac
  back to it, and check for drift over an hour.
