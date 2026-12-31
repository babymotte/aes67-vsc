/*
 * The state and statistics the virtual sound card publishes (see docs/design/monitoring.md), kept in
 * one store. Components read from it and never subscribe themselves.
 */
import { createEffect, createSignal, onCleanup } from "solid-js";
import { createStore, produce, reconcile } from "solid-js/store";
import type { PStateEvent, Value } from "worterbuch-js";
import { appName } from "./vscState";
import { pSubscribe, pSubscribeEvents } from "./worterbuch";
import type { ChannelGroups } from "./api";

export type Leg = "primary" | "secondary";
export const LEGS: Leg[] = ["primary", "secondary"];

/** Something that exists once per leg; `secondary` only for redundant streams. */
export type Legs<T> = { primary?: T; secondary?: T };

/** How often something happened, and when it last happened (ms since the epoch). */
export type EventCount = { count?: number; last?: number };

export type Duration = { frames?: number; millis?: number };

export type SenderLegStats = {
  up?: boolean;
  sentPackets?: number;
  droppedPackets?: EventCount;
  failedPackets?: EventCount;
};

export type SenderStats = {
  ptimeFrames?: number;
  packetSize?: number;
  legs?: Legs<SenderLegStats>;
  transmitDelay?: { averageMs?: number; maxMs?: number };
  maxSendDurationUs?: number;
  gaps?: EventCount;
  discardedPackets?: EventCount;
  rejectedPeriods?: EventCount;
};

/** The sender of a received stream, as its RTCP packets describe it. */
export type RtcpSender = {
  ssrc?: number;
  cname?: string | null;
  /** The sender ended the stream (RTCP BYE) and has not sent a report since. */
  ended?: boolean;
};

export type ReceiverLegStats = {
  up?: boolean;
  lostPackets?: EventCount;
  latePackets?: EventCount;
  sender?: RtcpSender;
};

/** A receiver of a sent stream, as its RTCP receiver reports describe it. */
export type RtcpReceiver = {
  ssrc?: number;
  cname?: string | null;
  address?: string;
  /** Between the receiver's last two reports, from 0 to 1. */
  fractionLost?: number;
  cumulativeLost?: number;
  jitterMs?: number;
  roundTripMs?: number | null;
};

export type ReceiverStats = {
  ptimeFrames?: number;
  packetSize?: number;
  delay?: Duration;
  networkDelay?: Duration;
  /** The smallest link offset that would have been enough recently. */
  requiredLinkOffset?: Duration;
  lostPackets?: EventCount;
  latePackets?: EventCount;
  muted?: boolean;
  legs?: Legs<ReceiverLegStats>;
  legSkew?: Duration;
};

/** How many packets arrived with which delay (from timestamp to arrival) since `started`. */
export type DelayHistogram = {
  /** Changes when the counting starts over (ms since the epoch). */
  started: number;
  binMs: number;
  /** Index and packet count; bin `i` holds the delays up to and including `(i + 1) * binMs`. */
  bins: [number, number][];
  /** Packets that arrived before their timestamps. */
  early: number;
  /** Packets with a delay beyond the last bin. */
  beyond: number;
  /** Packets that were received, but not measured. */
  unmeasured: number;
  sumMs: number;
};

/** Another sender on the network that announces the multicast address a sender sends to. */
export type AddressConflict = {
  address: string;
  sessionId: string;
  name: string;
  /** The address the other sender announces its session from. */
  origin: string;
};

/** A running sender or receiver. Streams that are not running are not published. */
export type Stream<S> = {
  label?: string;
  running?: boolean;
  stats?: S;
  config?: {
    linkOffset?: number;
    audioFormat?: { sampleRate?: number };
    rtcp?: boolean;
    [key: string]: unknown;
  };
  /** Receivers only; missing until packets have been received. */
  delayHistogram?: DelayHistogram;
  /** Senders only: the receivers that send RTCP reports, by leg and SSRC (hex). */
  rtcp?: Legs<Record<string, RtcpReceiver>>;
  /** Senders only; missing while there are none. */
  addressConflicts?: AddressConflict[];
};

export type PtpStatus = {
  available?: boolean;
  unavailableReason?: string | null;
  portState?: string | null;
  gmPresent?: boolean | null;
  grandmaster?: string | null;
  offsetFromMasterNs?: number | null;
  meanPathDelayNs?: number | null;
  stepsRemoved?: number | null;
};

export type PhcLegStatus = {
  interface?: string;
  device?: string;
  linkUp?: boolean | null;
  usable?: boolean;
  unusableReason?: string | null;
  frequencyOffsetPpm?: number;
  ptp?: PtpStatus;
};

export type ClockStatus = {
  mode?: "system" | "phc" | "statime";
  followedLeg?: Leg | null;
  legDifferenceNs?: number | null;
  failovers?: EventCount;
  lastFailover?: { from?: Leg; to?: Leg; timeChangeNs?: number };
  legs?: Legs<PhcLegStatus>;
  /** The status of the internal PTP client, in "statime" mode. */
  ptp?: PtpStatus;
};

/** The audio device as a whole. */
export type DeviceInfo = {
  /** e.g. "ALSA" or "JACK" */
  backend?: string;
  /** How applications find the device, e.g. "hw:2 (AES67)". */
  name?: string;
  inputs?: number;
  outputs?: number;
  sampleRate?: number;
  /** The frames the device moves on at once, if it has a fixed cycle (ALSA: the tick). */
  cycleFrames?: number;
};

/** One direction of a device that applications open (ALSA). */
export type DeviceStream = {
  state?:
    | "closed"
    | "open"
    | "setup"
    | "prepared"
    | "running"
    | "stopped"
    | "unknown";
  periodFrames?: number;
  bufferFrames?: number;
  opens?: number;
  xruns?: EventCount;
};

/** How punctual the device's cycles are (ALSA). */
export type DeviceTiming = {
  /** Cycles that started more than a cycle late. */
  lateCycles?: EventCount;
  /** The latest start of a cycle in the last second, in µs after it was due. */
  maxLateMicros?: number;
};

/** The audio device; empty while it is closed. */
export type DeviceStatus = {
  info?: DeviceInfo;
  /** `playback` carries audio to the network, `capture` from it. */
  streams?: { playback?: DeviceStream; capture?: DeviceStream };
  timing?: DeviceTiming;
  /** The channel groups in effect. */
  groups?: ChannelGroups;
};

export type MonitoringState = {
  clock: ClockStatus;
  device: DeviceStatus;
  tx: Record<string, Stream<SenderStats>>;
  rx: Record<string, Stream<ReceiverStats>>;
  /** The names of all configured streams, running or not, by ID. */
  configured: { tx: Record<string, string>; rx: Record<string, string> };
};

const empty = (): MonitoringState => ({
  clock: {},
  device: {},
  tx: {},
  rx: {},
  configured: { tx: {}, rx: {} },
});

const [monitoring, setMonitoring] = createStore<MonitoringState>(empty());

export { monitoring };

/** The current time, updated once per second, for "… ago" and "recently". */
const [now, setNow] = createSignal(Date.now());
export { now };

type Tree = { [key: string]: unknown };

function setPath(tree: Tree, path: string[], value: unknown) {
  let node = tree;
  for (const segment of path.slice(0, -1)) {
    const child = node[segment];
    if (child == null || typeof child !== "object" || Array.isArray(child)) {
      node[segment] = {};
    }
    node = node[segment] as Tree;
  }
  node[path[path.length - 1]] = value;
}

/** Remove a value and any objects that become empty by that. */
function deletePath(tree: Tree, path: string[]) {
  const [segment, ...rest] = path;
  if (rest.length === 0) {
    delete tree[segment];
    return;
  }
  const child = tree[segment];
  if (child == null || typeof child !== "object") {
    return;
  }
  deletePath(child as Tree, rest);
  if (Object.keys(child).length === 0) {
    delete tree[segment];
  }
}

type Subtree = "clock" | "device" | "tx" | "rx";

/** Apply worterbuch changes below `<app>/<subtree>` to the store. */
function applier(subtree: Subtree) {
  return (event: PStateEvent<Value>) =>
    setMonitoring(
      produce((state) => {
        const root = state as unknown as Tree;
        // keys are `<app>/<subtree>/…`; the app name has no slashes
        const path = (key: string) => key.split("/").slice(1);
        for (const { key, value } of event.keyValuePairs ?? []) {
          setPath(root, path(key), value);
        }
        for (const { key } of event.deleted ?? []) {
          deletePath(root, path(key));
        }
        // keep the subtree itself, even if everything below it was deleted
        if (root[subtree] == null) {
          root[subtree] = {};
        }
      }),
    );
}

/** Names of configured streams, from keys like `<app>/config/tx/<id>/name`. */
function names(aggregated: Map<string, string>): Record<string, string> {
  const result: Record<string, string> = {};
  for (const [key, name] of aggregated) {
    result[key.split("/")[3]] = name;
  }
  return result;
}

/** Feeds the monitoring store; render once at the root. */
export function Monitoring() {
  createEffect(() => {
    const app = appName();
    setMonitoring(reconcile(empty()));
    if (!app) {
      return;
    }
    for (const subtree of ["clock", "device", "tx", "rx"] as const) {
      pSubscribeEvents(`${app}/${subtree}/#`, applier(subtree), () =>
        setMonitoring(subtree, reconcile({})),
      );
    }
    pSubscribe<string>(`${app}/config/tx/?/name`, (aggregated) =>
      setMonitoring("configured", "tx", reconcile(names(aggregated))),
    );
    pSubscribe<string>(`${app}/config/rx/?/name`, (aggregated) =>
      setMonitoring("configured", "rx", reconcile(names(aggregated))),
    );
  });

  const timer = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(timer));

  return null;
}
