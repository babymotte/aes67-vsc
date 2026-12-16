/* SPDX-License-Identifier: (GPL-2.0 WITH Linux-syscall-note) OR MIT */
/*
 * Interface between the snd-aes67vsc kernel module and the AES67 virtual sound card (VSC).
 *
 * Copyright (C) 2026 Michael Bachmann
 *
 * The module provides /dev/aes67vsc. A process that opens it can create one ALSA sound card, whose
 * audio buffers it shares through mmap and whose position it advances with ticks. The card exists
 * until the process destroys it or closes the file, e.g. by exiting or crashing.
 *
 * Memory layout of the mapping (offset 0, length aes67vsc_card_config.mmap_size):
 *
 *   control_offset   struct aes67vsc_control, written by the kernel
 *   capture_offset   capture ring:  ring_frames x capture_channels  x int32, interleaved
 *   playback_offset  playback ring: ring_frames x playback_channels x int32, interleaved
 *
 * "Capture" and "playback" are seen from ALSA applications: the VSC writes audio it received from
 * the network into the capture ring and reads audio to send from the playback ring.
 *
 * Time is counted in media frames (frames of the media clock since the PTP epoch). Each tick tells
 * the kernel that all frames before tick.frame have been processed. While a stream runs, media
 * frame f is at ring position (f - start_frame) % ring_frames.
 */
#ifndef AES67VSC_UAPI_H
#define AES67VSC_UAPI_H

#include <linux/ioctl.h>
#include <linux/types.h>

#define AES67VSC_ABI_VERSION 1

#define AES67VSC_DEVICE_PATH "/dev/aes67vsc"

#define AES67VSC_MAX_CHANNELS 512
#define AES67VSC_MIN_RATE 8000
#define AES67VSC_MAX_RATE 384000
/* upper limit of both rings together */
#define AES67VSC_MAX_RING_BYTES (128u << 20)

#define AES67VSC_ID_LEN 16
#define AES67VSC_NAME_LEN 32

/* sample format of both rings; the only one for now */
#define AES67VSC_FORMAT_S32_LE 0

/* index of a direction in aes67vsc_control.streams and aes67vsc_tick.seq */
#define AES67VSC_PLAYBACK 0
#define AES67VSC_CAPTURE 1

/* state of a direction, as the ALSA application drives it */
#define AES67VSC_STATE_CLOSED 0   /* no application has the stream open */
#define AES67VSC_STATE_OPEN 1     /* opened, hardware parameters not set yet */
#define AES67VSC_STATE_SETUP 2    /* hardware parameters set */
#define AES67VSC_STATE_PREPARED 3 /* ready to start */
#define AES67VSC_STATE_RUNNING 4  /* the ring is in use from start_frame on */
#define AES67VSC_STATE_STOPPED 5  /* stopped, e.g. after an xrun or drain */

struct aes67vsc_card_config {
	/* in: the card's ALSA id (e.g. "AES67", see /proc/asound/cards) and name, NUL-terminated;
	 * out: the id the card got, which differs if another card has the id already (e.g. "AES67_1") */
	char id[AES67VSC_ID_LEN];
	char name[AES67VSC_NAME_LEN];
	/* in: sample rate in Hz */
	__u32 rate;
	/* in: channels of the capture ring (network to host) and of the playback ring (host to network);
	 * one of them may be 0 */
	__u32 capture_channels;
	__u32 playback_channels;
	/* in: frames per tick; ALSA periods are multiples of it */
	__u32 tick_frames;
	/* in: frames in each ring, a multiple of tick_frames and at least twice it; also the ALSA
	 * buffer size */
	__u32 ring_frames;
	/* in: AES67VSC_FORMAT_* */
	__u32 format;
	/* out: the ALSA card number */
	__s32 card_index;
	/* in: frame f of the playback ring goes out with media time f + playback_delay_frames; reported
	 * to applications as delay. At most ring_frames. Modules before 0.3.0 ignore it. */
	__u32 playback_delay_frames;
	/* out: the mapping to create and where its parts are, in bytes; offsets are page-aligned */
	__u64 mmap_size;
	__u64 control_offset;
	__u64 capture_offset;
	__u64 playback_offset;
	__u64 reserved[4];
};

struct aes67vsc_tick {
	/* all frames before this media frame have been processed: written to the capture ring and read
	 * from the playback ring; a multiple of tick_frames. If it went backwards or advanced by more than
	 * a ring since the last tick (the media clock stepped, or the VSC stalled), running streams are
	 * stopped with an xrun. */
	__u64 frame;
	/* CLOCK_MONOTONIC time of that frame, in nanoseconds */
	__u64 monotonic_ns;
	/* aes67vsc_stream_status.seq of each direction as the VSC saw it when it processed this tick.
	 * A direction that started after that is anchored at this tick instead, so the VSC never misses
	 * the first frames of a stream. */
	__u32 seq[2];
	__u64 reserved[2];
};

/*
 * The state of one direction. The kernel makes seq odd while it changes the other fields and even
 * again when it is done: read seq, the fields, then seq again, and retry if it was odd or changed.
 * Every change, including a stop and restart between two ticks, changes seq.
 */
struct aes67vsc_stream_status {
	__u32 seq;
	__u32 state;
	/* the media frame at ring position 0 while running */
	__u64 start_frame;
	/* the period and buffer size the application chose, in frames; 0 before hw_params */
	__u32 period_frames;
	__u32 buffer_frames;
	/* how often an application opened the stream, and how often it overran or underran */
	__u32 opens;
	__u32 xruns;
	__u64 reserved[4];
};

struct aes67vsc_control {
	__u32 abi_version;
	__u32 reserved0;
	/* the frame of the last tick */
	__u64 last_frame;
	struct aes67vsc_stream_status streams[2];
};

#define AES67VSC_IOC_MAGIC 0xA6

/* writes AES67VSC_ABI_VERSION */
#define AES67VSC_IOC_GET_VERSION _IOR(AES67VSC_IOC_MAGIC, 0x00, __u32)
/* creates and registers the card; once per open file */
#define AES67VSC_IOC_CREATE_CARD _IOWR(AES67VSC_IOC_MAGIC, 0x01, struct aes67vsc_card_config)
/* advances the card to tick.frame */
#define AES67VSC_IOC_TICK _IOW(AES67VSC_IOC_MAGIC, 0x02, struct aes67vsc_tick)
/* disconnects the card; applications that still use it get errors. Closing the file does the same. */
#define AES67VSC_IOC_DESTROY_CARD _IO(AES67VSC_IOC_MAGIC, 0x03)

#endif /* AES67VSC_UAPI_H */
