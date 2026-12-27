// SPDX-License-Identifier: GPL-2.0-only
/*
 * snd-aes67vsc: an ALSA sound card driven from userspace by the AES67 virtual sound card (VSC).
 *
 * Copyright (C) 2026 Michael Bachmann
 *
 * The card has no hardware and no clock. A process opens /dev/aes67vsc and creates the card; the
 * card's audio buffers ("rings") are shared with that process through mmap, and the process moves
 * the card's position forward with ticks, timed by its PTP media clock. ALSA applications read and
 * write the same rings through the PCM, without copies in the kernel. See aes67vsc_uapi.h.
 *
 * Lifetimes:
 *  - The rings and the control page live in one vmalloc area (struct vsc_buffer), referenced by the
 *    card and by the file that created it. Mappings keep their file open: a mapping of
 *    /dev/aes67vsc keeps that file, a mapping of the PCM keeps the PCM file and so the card. The
 *    buffer is therefore freed only after every mapping of it is gone.
 *  - Closing the file (or AES67VSC_IOC_DESTROY_CARD) disconnects the card, like unplugging a USB
 *    card. Applications that still have it open get errors; the card is freed when they close it.
 *  - vsc_card lives in the card's private data and is freed with the card. The file forgets it when
 *    it disconnects the card and never touches it afterwards.
 *
 * Locking:
 *  - vsc_file.lock serializes the ioctls of one file and protects vsc_file.card.
 *  - vsc_card.tick_lock is held for a whole tick. Opening and closing a substream take it too, so a
 *    tick never uses a substream that is being closed.
 *  - vsc_card.lock (spinlock, irqs off) protects the stream state and the control page. It is taken
 *    inside the PCM stream lock (trigger) and never the other way round: snd_pcm_period_elapsed()
 *    is called without it.
 */

#include <linux/fs.h>
#include <linux/kref.h>
#include <linux/math64.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/timekeeping.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include <sound/core.h>
#include <sound/pcm.h>

#include "aes67vsc_uapi.h"

#define DRIVER_NAME "aes67vsc"
#define SAMPLE_BYTES 4
/*
 * How long read/write wait for the card to move before they fail with EIO. The default (1.1 buffers)
 * is too short to outlast a VSC stall, which ends in an xrun once the VSC ticks again; if the VSC
 * dies instead, its file is closed and the card disconnected anyway.
 */
#define WAIT_TIME_MS 2000
/* how well the tick's CLOCK_MONOTONIC time matches its frame: the VSC maps PTP time to it exactly */
#define TSTAMP_ACCURACY_NS 1000

static_assert(AES67VSC_PLAYBACK == SNDRV_PCM_STREAM_PLAYBACK);
static_assert(AES67VSC_CAPTURE == SNDRV_PCM_STREAM_CAPTURE);
static_assert(sizeof(struct aes67vsc_control) <= PAGE_SIZE);

static struct miscdevice vsc_misc;

/* The control page and both rings, in one area shared with the VSC and with ALSA applications. */
struct vsc_buffer {
	struct kref ref;
	void *area;
	size_t size;
	struct aes67vsc_control *control;
	size_t ring_offset[2];
	size_t ring_bytes[2];
};

struct vsc_stream {
	/* while an application has the stream open; changed under tick_lock and lock */
	struct snd_pcm_substream *substream;
	/* the ring as the PCM's buffer */
	struct snd_dma_buffer dma;
	bool running;
	/* the next tick anchors the stream (it started before the first tick) */
	bool anchor;
	/* the xrun that stopped the stream has been counted */
	bool xrun_counted;
	u64 start_frame;
	u32 period_frames;
	/* periods elapsed since the start */
	u64 periods;
	/* the PCM position, read by vsc_pcm_pointer() */
	snd_pcm_uframes_t pos;
};

struct vsc_card {
	struct snd_card *card;
	struct vsc_buffer *buf;
	struct aes67vsc_card_config config;
	struct mutex tick_lock;
	spinlock_t lock;
	bool ticked;
	u64 last_frame;
	u64 last_ns;
	struct vsc_stream streams[2];
};

struct vsc_file {
	struct mutex lock;
	/* the card this file created, until it is disconnected */
	struct vsc_card *card;
	/* the file's reference to the buffer, kept until release, so mappings stay valid */
	struct vsc_buffer *buf;
	bool created;
};

/* buffer */

static void vsc_buffer_release(struct kref *ref)
{
	struct vsc_buffer *buf = container_of(ref, struct vsc_buffer, ref);

	vfree(buf->area);
	kfree(buf);
}

static void vsc_buffer_put(struct vsc_buffer *buf)
{
	kref_put(&buf->ref, vsc_buffer_release);
}

static struct vsc_buffer *vsc_buffer_alloc(const struct aes67vsc_card_config *cfg)
{
	struct vsc_buffer *buf;
	u64 playback = (u64)cfg->ring_frames * cfg->playback_channels * SAMPLE_BYTES;
	u64 capture = (u64)cfg->ring_frames * cfg->capture_channels * SAMPLE_BYTES;

	buf = kzalloc(sizeof(*buf), GFP_KERNEL);
	if (!buf)
		return NULL;
	kref_init(&buf->ref);
	buf->ring_bytes[AES67VSC_PLAYBACK] = playback;
	buf->ring_bytes[AES67VSC_CAPTURE] = capture;
	buf->ring_offset[AES67VSC_CAPTURE] = PAGE_SIZE;
	buf->ring_offset[AES67VSC_PLAYBACK] = PAGE_SIZE + PAGE_ALIGN(capture);
	buf->size = PAGE_SIZE + PAGE_ALIGN(capture) + PAGE_ALIGN(playback);
	/* zeroed: rings start out silent */
	buf->area = vmalloc_user(buf->size);
	if (!buf->area) {
		kfree(buf);
		return NULL;
	}
	buf->control = buf->area;
	buf->control->abi_version = AES67VSC_ABI_VERSION;
	return buf;
}

/* control page; all under vsc_card.lock */

static struct aes67vsc_stream_status *vsc_status(struct vsc_card *vc, int dir)
{
	return &vc->buf->control->streams[dir];
}

static void vsc_status_begin(struct aes67vsc_stream_status *s)
{
	WRITE_ONCE(s->seq, s->seq + 1);
	smp_wmb();
}

static void vsc_status_end(struct aes67vsc_stream_status *s)
{
	smp_wmb();
	WRITE_ONCE(s->seq, s->seq + 1);
}

static void vsc_set_state(struct vsc_card *vc, int dir, u32 state)
{
	struct aes67vsc_stream_status *s = vsc_status(vc, dir);

	vsc_status_begin(s);
	WRITE_ONCE(s->state, state);
	vsc_status_end(s);
}

/* counts the xrun that stopped a stream once; under vsc_card.lock, with the substream open */
static void vsc_count_xrun(struct vsc_card *vc, int dir)
{
	struct vsc_stream *st = &vc->streams[dir];
	struct aes67vsc_stream_status *s = vsc_status(vc, dir);

	if (st->xrun_counted || st->running ||
	    READ_ONCE(st->substream->runtime->state) != SNDRV_PCM_STATE_XRUN)
		return;
	st->xrun_counted = true;
	vsc_status_begin(s);
	WRITE_ONCE(s->xruns, s->xruns + 1);
	vsc_status_end(s);
}

/* PCM */

static int vsc_pcm_open(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	struct snd_pcm_runtime *runtime = substream->runtime;
	const struct aes67vsc_card_config *cfg = &vc->config;
	int dir = substream->stream;
	u32 channels = dir == AES67VSC_PLAYBACK ? cfg->playback_channels : cfg->capture_channels;
	size_t frame_bytes = (size_t)channels * SAMPLE_BYTES;
	struct vsc_stream *st = &vc->streams[dir];
	struct aes67vsc_stream_status *s;
	unsigned long flags;
	int err;

	runtime->hw = (struct snd_pcm_hardware){
		.info = SNDRV_PCM_INFO_MMAP | SNDRV_PCM_INFO_MMAP_VALID | SNDRV_PCM_INFO_INTERLEAVED |
			SNDRV_PCM_INFO_BLOCK_TRANSFER | SNDRV_PCM_INFO_HAS_LINK_ATIME |
			SNDRV_PCM_INFO_HAS_LINK_SYNCHRONIZED_ATIME,
		.formats = SNDRV_PCM_FMTBIT_S32_LE,
		.rates = snd_pcm_rate_to_rate_bit(cfg->rate),
		.rate_min = cfg->rate,
		.rate_max = cfg->rate,
		.channels_min = channels,
		.channels_max = channels,
		.buffer_bytes_max = cfg->ring_frames * frame_bytes,
		.period_bytes_min = cfg->tick_frames * frame_bytes,
		.period_bytes_max = cfg->ring_frames / 2 * frame_bytes,
		.periods_min = 2,
		.periods_max = cfg->ring_frames / cfg->tick_frames,
	};
	substream->wait_time = WAIT_TIME_MS;

	/* the buffer is the ring; periods are whole ticks and divide it */
	err = snd_pcm_hw_constraint_minmax(runtime, SNDRV_PCM_HW_PARAM_BUFFER_SIZE,
					   cfg->ring_frames, cfg->ring_frames);
	if (err < 0)
		return err;
	err = snd_pcm_hw_constraint_step(runtime, 0, SNDRV_PCM_HW_PARAM_PERIOD_SIZE,
					 cfg->tick_frames);
	if (err < 0)
		return err;
	err = snd_pcm_hw_constraint_integer(runtime, SNDRV_PCM_HW_PARAM_PERIODS);
	if (err < 0)
		return err;

	mutex_lock(&vc->tick_lock);
	spin_lock_irqsave(&vc->lock, flags);
	st->substream = substream;
	st->running = false;
	st->period_frames = 0;
	s = vsc_status(vc, dir);
	vsc_status_begin(s);
	WRITE_ONCE(s->state, AES67VSC_STATE_OPEN);
	WRITE_ONCE(s->period_frames, 0);
	WRITE_ONCE(s->buffer_frames, 0);
	WRITE_ONCE(s->opens, s->opens + 1);
	vsc_status_end(s);
	spin_unlock_irqrestore(&vc->lock, flags);
	mutex_unlock(&vc->tick_lock);
	return 0;
}

static int vsc_pcm_close(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	struct vsc_stream *st = &vc->streams[substream->stream];
	unsigned long flags;

	/* waits for a tick that may still use the substream */
	mutex_lock(&vc->tick_lock);
	spin_lock_irqsave(&vc->lock, flags);
	st->substream = NULL;
	st->running = false;
	vsc_set_state(vc, substream->stream, AES67VSC_STATE_CLOSED);
	spin_unlock_irqrestore(&vc->lock, flags);
	mutex_unlock(&vc->tick_lock);
	return 0;
}

static int vsc_pcm_hw_params(struct snd_pcm_substream *substream, struct snd_pcm_hw_params *params)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	int dir = substream->stream;
	struct vsc_stream *st = &vc->streams[dir];
	struct aes67vsc_stream_status *s;
	unsigned long flags;

	st->dma = (struct snd_dma_buffer){
		.dev = { .type = SNDRV_DMA_TYPE_VMALLOC },
		.area = vc->buf->area + vc->buf->ring_offset[dir],
		.bytes = vc->buf->ring_bytes[dir],
	};
	snd_pcm_set_runtime_buffer(substream, &st->dma);

	spin_lock_irqsave(&vc->lock, flags);
	st->period_frames = params_period_size(params);
	s = vsc_status(vc, dir);
	vsc_status_begin(s);
	WRITE_ONCE(s->state, AES67VSC_STATE_SETUP);
	WRITE_ONCE(s->period_frames, st->period_frames);
	WRITE_ONCE(s->buffer_frames, params_buffer_size(params));
	vsc_status_end(s);
	spin_unlock_irqrestore(&vc->lock, flags);
	return 0;
}

static int vsc_pcm_hw_free(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	unsigned long flags;

	snd_pcm_set_runtime_buffer(substream, NULL);
	spin_lock_irqsave(&vc->lock, flags);
	vsc_set_state(vc, substream->stream, AES67VSC_STATE_OPEN);
	spin_unlock_irqrestore(&vc->lock, flags);
	return 0;
}

static int vsc_pcm_prepare(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	struct vsc_stream *st = &vc->streams[substream->stream];
	unsigned long flags;

	spin_lock_irqsave(&vc->lock, flags);
	/* recovering from an xrun that no tick saw: the stream is still in the XRUN state here */
	if (st->substream)
		vsc_count_xrun(vc, substream->stream);
	st->running = false;
	WRITE_ONCE(st->pos, 0);
	vsc_set_state(vc, substream->stream, AES67VSC_STATE_PREPARED);
	spin_unlock_irqrestore(&vc->lock, flags);
	return 0;
}

static int vsc_pcm_trigger(struct snd_pcm_substream *substream, int cmd)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	int dir = substream->stream;
	struct vsc_stream *st = &vc->streams[dir];
	struct aes67vsc_stream_status *s = vsc_status(vc, dir);
	unsigned long flags;
	int err = 0;

	spin_lock_irqsave(&vc->lock, flags);
	switch (cmd) {
	case SNDRV_PCM_TRIGGER_START:
		/* the ring starts at the last tick: the next tick processes its first frames */
		st->start_frame = vc->last_frame;
		st->anchor = !vc->ticked;
		st->periods = 0;
		st->xrun_counted = false;
		WRITE_ONCE(st->pos, 0);
		st->running = true;
		vsc_status_begin(s);
		WRITE_ONCE(s->state, AES67VSC_STATE_RUNNING);
		WRITE_ONCE(s->start_frame, st->start_frame);
		vsc_status_end(s);
		break;
	case SNDRV_PCM_TRIGGER_STOP:
	case SNDRV_PCM_TRIGGER_SUSPEND:
		st->running = false;
		vsc_set_state(vc, dir, AES67VSC_STATE_STOPPED);
		break;
	default:
		err = -EINVAL;
	}
	spin_unlock_irqrestore(&vc->lock, flags);
	return err;
}

static int vsc_pcm_sync_stop(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);

	/* a tick that is still signalling a period of the stopped stream ends before this returns */
	mutex_lock(&vc->tick_lock);
	mutex_unlock(&vc->tick_lock);
	return 0;
}

/* frames of media time since the last tick, at most a tick */
static u64 vsc_frames_since_tick(struct vsc_card *vc)
{
	u64 last_ns = READ_ONCE(vc->last_ns);
	u64 now = ktime_get_ns();

	if (!READ_ONCE(vc->ticked) || now <= last_ns)
		return 0;
	return min_t(u64, mul_u64_u32_div(now - last_ns, vc->config.rate, NSEC_PER_SEC),
		     vc->config.tick_frames);
}

static snd_pcm_uframes_t vsc_pcm_pointer(struct snd_pcm_substream *substream)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);

	/*
	 * The position moves once per tick. Captured frames are as old as the time since that tick
	 * says, so the capture delay grows smoothly between ticks instead of in steps. The frame at the
	 * playback position goes out at its media time plus the playback delay, which is that much
	 * minus the time since the tick away.
	 */
	u64 since_tick = vsc_frames_since_tick(vc);
	u32 playback_delay = vc->config.playback_delay_frames;

	if (substream->stream == SNDRV_PCM_STREAM_CAPTURE)
		substream->runtime->delay = since_tick;
	else
		substream->runtime->delay = playback_delay > since_tick ? playback_delay - since_tick : 0;
	return READ_ONCE(vc->streams[substream->stream].pos);
}

/*
 * Link timestamps: the frames the card has moved since the stream started, and the CLOCK_MONOTONIC
 * time at which it got there, both as of the last tick. The VSC derives that time from the PTP media
 * clock, so the two are synchronized.
 */
static int vsc_pcm_get_time_info(struct snd_pcm_substream *substream, struct timespec64 *system_ts,
				 struct timespec64 *audio_ts,
				 struct snd_pcm_audio_tstamp_config *config,
				 struct snd_pcm_audio_tstamp_report *report)
{
	struct vsc_card *vc = snd_pcm_substream_chip(substream);
	struct vsc_stream *st = &vc->streams[substream->stream];
	unsigned long flags;
	u64 frames = 0, ns;

	switch (config->type_requested) {
	case SNDRV_PCM_AUDIO_TSTAMP_TYPE_LINK:
	case SNDRV_PCM_AUDIO_TSTAMP_TYPE_LINK_SYNCHRONIZED:
		break;
	default:
		report->actual_type = SNDRV_PCM_AUDIO_TSTAMP_TYPE_DEFAULT;
		return 0;
	}

	spin_lock_irqsave(&vc->lock, flags);
	if (!vc->ticked) {
		spin_unlock_irqrestore(&vc->lock, flags);
		report->actual_type = SNDRV_PCM_AUDIO_TSTAMP_TYPE_DEFAULT;
		return 0;
	}
	ns = vc->last_ns;
	if (st->running && vc->last_frame > st->start_frame)
		frames = vc->last_frame - st->start_frame;
	spin_unlock_irqrestore(&vc->lock, flags);

	/* at the tick, the playback delay is all of it and capture has none */
	if (config->report_delay && substream->stream == SNDRV_PCM_STREAM_PLAYBACK)
		frames -= min_t(u64, frames, vc->config.playback_delay_frames);

	*system_ts = ns_to_timespec64(ns);
	*audio_ts = ns_to_timespec64(mul_u64_u32_div(frames, NSEC_PER_SEC, vc->config.rate));
	report->actual_type = config->type_requested;
	report->accuracy_report = 1;
	report->accuracy = TSTAMP_ACCURACY_NS;
	return 0;
}

static struct page *vsc_pcm_page(struct snd_pcm_substream *substream, unsigned long offset)
{
	return vmalloc_to_page(substream->runtime->dma_area + offset);
}

static const struct snd_pcm_ops vsc_pcm_ops = {
	.open = vsc_pcm_open,
	.close = vsc_pcm_close,
	.hw_params = vsc_pcm_hw_params,
	.hw_free = vsc_pcm_hw_free,
	.prepare = vsc_pcm_prepare,
	.trigger = vsc_pcm_trigger,
	.sync_stop = vsc_pcm_sync_stop,
	.pointer = vsc_pcm_pointer,
	.get_time_info = vsc_pcm_get_time_info,
	.page = vsc_pcm_page,
};

/* tick */

static int vsc_tick(struct vsc_card *vc, const struct aes67vsc_tick *tick)
{
	struct snd_pcm_substream *elapsed[2] = {};
	struct snd_pcm_substream *lost[2] = {};
	unsigned long flags;
	bool jump;
	int dir;

	mutex_lock(&vc->tick_lock);
	spin_lock_irqsave(&vc->lock, flags);
	/* the media clock stepped backwards, or more than a ring passed since the last tick: running
	 * streams have lost their place in the ring */
	jump = vc->ticked && (tick->frame < vc->last_frame ||
			      tick->frame - vc->last_frame > vc->config.ring_frames);
	WRITE_ONCE(vc->ticked, true);
	vc->last_frame = tick->frame;
	WRITE_ONCE(vc->last_ns, tick->monotonic_ns);
	WRITE_ONCE(vc->buf->control->last_frame, tick->frame);

	for (dir = 0; dir < 2; dir++) {
		struct vsc_stream *st = &vc->streams[dir];
		struct aes67vsc_stream_status *s = vsc_status(vc, dir);
		u64 frames, periods;

		if (!st->running || !st->substream || !st->period_frames)
			continue;
		if (jump) {
			lost[dir] = st->substream;
			continue;
		}
		if (st->anchor || tick->seq[dir] != s->seq) {
			/* the VSC has not seen this run of the stream yet, so it did not process its
			 * frames for this tick: the stream starts here instead */
			st->anchor = false;
			st->start_frame = tick->frame;
			st->periods = 0;
			WRITE_ONCE(st->pos, 0);
			vsc_status_begin(s);
			WRITE_ONCE(s->start_frame, st->start_frame);
			vsc_status_end(s);
			continue;
		}
		frames = tick->frame - st->start_frame;
		WRITE_ONCE(st->pos, (snd_pcm_uframes_t)do_div(frames, vc->config.ring_frames));
		frames = tick->frame - st->start_frame;
		periods = div_u64(frames, st->period_frames);
		if (periods != st->periods) {
			st->periods = periods;
			elapsed[dir] = st->substream;
		}
	}
	spin_unlock_irqrestore(&vc->lock, flags);

	/* may stop the stream (xrun), which takes vc->lock in trigger */
	for (dir = 0; dir < 2; dir++) {
		if (elapsed[dir])
			snd_pcm_period_elapsed(elapsed[dir]);
		if (lost[dir])
			snd_pcm_stop_xrun(lost[dir]);
	}

	/* count xruns, whether ALSA noticed them in this tick or while the application asked */
	spin_lock_irqsave(&vc->lock, flags);
	for (dir = 0; dir < 2; dir++)
		if (vc->streams[dir].substream)
			vsc_count_xrun(vc, dir);
	spin_unlock_irqrestore(&vc->lock, flags);
	mutex_unlock(&vc->tick_lock);
	return 0;
}

/* card */

static void vsc_card_private_free(struct snd_card *card)
{
	struct vsc_card *vc = card->private_data;

	vsc_buffer_put(vc->buf);
}

static int vsc_check_config(struct aes67vsc_card_config *cfg)
{
	u64 bytes;

	if (strnlen(cfg->id, AES67VSC_ID_LEN) == AES67VSC_ID_LEN || !cfg->id[0])
		return -EINVAL;
	if (strnlen(cfg->name, AES67VSC_NAME_LEN) == AES67VSC_NAME_LEN || !cfg->name[0])
		return -EINVAL;
	if (cfg->format != AES67VSC_FORMAT_S32_LE)
		return -EINVAL;
	if (cfg->rate < AES67VSC_MIN_RATE || cfg->rate > AES67VSC_MAX_RATE)
		return -EINVAL;
	if (cfg->capture_channels > AES67VSC_MAX_CHANNELS ||
	    cfg->playback_channels > AES67VSC_MAX_CHANNELS ||
	    (!cfg->capture_channels && !cfg->playback_channels))
		return -EINVAL;
	if (!cfg->tick_frames || cfg->ring_frames % cfg->tick_frames ||
	    cfg->ring_frames / cfg->tick_frames < 2)
		return -EINVAL;
	if (cfg->playback_delay_frames > cfg->ring_frames)
		return -EINVAL;
	bytes = (u64)cfg->ring_frames * (cfg->capture_channels + cfg->playback_channels) *
		SAMPLE_BYTES;
	if (bytes > AES67VSC_MAX_RING_BYTES)
		return -EINVAL;
	return 0;
}

static int vsc_create_card(struct vsc_file *vf, struct aes67vsc_card_config __user *arg)
{
	struct aes67vsc_card_config cfg;
	struct vsc_buffer *buf;
	struct snd_card *card;
	struct snd_pcm *pcm;
	struct vsc_card *vc;
	int err;

	if (copy_from_user(&cfg, arg, sizeof(cfg)))
		return -EFAULT;
	if (vf->created)
		return -EBUSY;
	err = vsc_check_config(&cfg);
	if (err)
		return err;

	/* this reference is the file's */
	buf = vsc_buffer_alloc(&cfg);
	if (!buf)
		return -ENOMEM;

	err = snd_card_new(vsc_misc.this_device, -1 /* first free */, cfg.id, THIS_MODULE,
			   sizeof(*vc), &card);
	if (err < 0) {
		vsc_buffer_put(buf);
		return err;
	}
	vc = card->private_data;
	vc->card = card;
	vc->config = cfg;
	mutex_init(&vc->tick_lock);
	spin_lock_init(&vc->lock);
	/* the card's reference, dropped when the card is freed */
	kref_get(&buf->ref);
	vc->buf = buf;
	card->private_free = vsc_card_private_free;

	strscpy(card->driver, "AES67VSC", sizeof(card->driver));
	strscpy(card->shortname, cfg.name, sizeof(card->shortname));
	snprintf(card->longname, sizeof(card->longname), "%s (AES67 virtual sound card)",
		 cfg.name);

	err = snd_pcm_new(card, "AES67", 0, cfg.playback_channels ? 1 : 0,
			  cfg.capture_channels ? 1 : 0, &pcm);
	if (err < 0)
		goto free_card;
	pcm->private_data = vc;
	strscpy(pcm->name, cfg.name, sizeof(pcm->name));
	if (cfg.playback_channels)
		snd_pcm_set_ops(pcm, SNDRV_PCM_STREAM_PLAYBACK, &vsc_pcm_ops);
	if (cfg.capture_channels)
		snd_pcm_set_ops(pcm, SNDRV_PCM_STREAM_CAPTURE, &vsc_pcm_ops);

	err = snd_card_register(card);
	if (err < 0)
		goto free_card;

	vf->card = vc;
	vf->buf = buf;
	vf->created = true;

	cfg.card_index = card->number;
	strscpy(cfg.id, card->id, sizeof(cfg.id));
	cfg.mmap_size = buf->size;
	cfg.control_offset = 0;
	cfg.capture_offset = buf->ring_offset[AES67VSC_CAPTURE];
	cfg.playback_offset = buf->ring_offset[AES67VSC_PLAYBACK];
	/* the card exists either way; it goes away with the file */
	if (copy_to_user(arg, &cfg, sizeof(cfg)))
		return -EFAULT;
	return 0;

free_card:
	snd_card_free(card);
	vsc_buffer_put(buf);
	return err;
}

/* under vf->lock */
static void vsc_destroy_card(struct vsc_file *vf)
{
	struct vsc_card *vc = vf->card;

	if (!vc)
		return;
	vf->card = NULL;
	/* disconnects now, frees once applications have closed the card; vc is gone after this */
	snd_card_free_when_closed(vc->card);
}

/* file */

static int vsc_open(struct inode *inode, struct file *file)
{
	struct vsc_file *vf = kzalloc(sizeof(*vf), GFP_KERNEL);

	if (!vf)
		return -ENOMEM;
	mutex_init(&vf->lock);
	file->private_data = vf;
	return 0;
}

static int vsc_release(struct inode *inode, struct file *file)
{
	struct vsc_file *vf = file->private_data;

	/* no mapping of this file is left, and no ioctl runs */
	vsc_destroy_card(vf);
	if (vf->buf)
		vsc_buffer_put(vf->buf);
	mutex_destroy(&vf->lock);
	kfree(vf);
	return 0;
}

static long vsc_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct vsc_file *vf = file->private_data;
	void __user *uarg = (void __user *)arg;
	struct aes67vsc_tick tick;
	long err;

	switch (cmd) {
	case AES67VSC_IOC_GET_VERSION:
		return put_user((__u32)AES67VSC_ABI_VERSION, (__u32 __user *)uarg);
	case AES67VSC_IOC_CREATE_CARD:
		mutex_lock(&vf->lock);
		err = vsc_create_card(vf, uarg);
		mutex_unlock(&vf->lock);
		return err;
	case AES67VSC_IOC_TICK:
		if (copy_from_user(&tick, uarg, sizeof(tick)))
			return -EFAULT;
		mutex_lock(&vf->lock);
		err = vf->card ? vsc_tick(vf->card, &tick) : -ENODEV;
		mutex_unlock(&vf->lock);
		return err;
	case AES67VSC_IOC_DESTROY_CARD:
		mutex_lock(&vf->lock);
		err = vf->card ? 0 : -ENODEV;
		vsc_destroy_card(vf);
		mutex_unlock(&vf->lock);
		return err;
	default:
		return -ENOTTY;
	}
}

static int vsc_mmap(struct file *file, struct vm_area_struct *vma)
{
	struct vsc_file *vf = file->private_data;
	unsigned long size = vma->vm_end - vma->vm_start;
	unsigned long offset = vma->vm_pgoff << PAGE_SHIFT;
	int err;

	mutex_lock(&vf->lock);
	if (!vf->buf) {
		err = -ENODEV;
	} else if (vma->vm_pgoff > (vf->buf->size >> PAGE_SHIFT) ||
		   size > vf->buf->size - offset) {
		err = -EINVAL;
	} else {
		/* the mapping keeps the file, and with it vf->buf, until it is unmapped */
		err = remap_vmalloc_range(vma, vf->buf->area, vma->vm_pgoff);
	}
	mutex_unlock(&vf->lock);
	return err;
}

static const struct file_operations vsc_fops = {
	.owner = THIS_MODULE,
	.open = vsc_open,
	.release = vsc_release,
	.unlocked_ioctl = vsc_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
	.mmap = vsc_mmap,
	.llseek = noop_llseek,
};

static struct miscdevice vsc_misc = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = DRIVER_NAME,
	.fops = &vsc_fops,
	.mode = 0660,
};

module_misc_device(vsc_misc);

MODULE_AUTHOR("Michael Bachmann");
MODULE_DESCRIPTION("ALSA sound card driven by the AES67 virtual sound card");
MODULE_LICENSE("GPL");
MODULE_VERSION("0.3.0");
