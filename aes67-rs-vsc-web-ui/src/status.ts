/*
 * How healthy a stream or the clock is, derived from the monitoring data. All views use these rules,
 * see docs/design/web-ui.md.
 */
import {
  LEGS,
  type ClockStatus,
  type DeviceStatus,
  type EventCount,
  type Leg,
  type Legs,
  type ReceiverStats,
  type SenderStats,
  type Stream,
} from "./monitoring";

/** `neutral`: nothing to judge, e.g. a stream that is not running. */
export type Level = "ok" | "warn" | "error" | "neutral";

/** A counter that changed this recently counts as a current problem. */
export const RECENT_MS = 10_000;

export type Reason = { level: Level; text: string };

export type Assessment = {
  level: Level;
  /** Why the level is not ok, most severe first. */
  reasons: Reason[];
};

const severity: Record<Level, number> = {
  neutral: 0,
  ok: 1,
  warn: 2,
  error: 3,
};

function assess(reasons: Reason[]): Assessment {
  const sorted = [...reasons].sort(
    (a, b) => severity[b.level] - severity[a.level],
  );
  return { level: sorted[0]?.level ?? "ok", reasons: sorted };
}

export function recent(events: EventCount | undefined, now: number): boolean {
  return events?.last != null && now - events.last < RECENT_MS;
}

/** The legs a stream has, according to its stats. */
export function legsOf<T>(legs: Legs<T> | undefined): Leg[] {
  return LEGS.filter((leg) => legs?.[leg] != null);
}

/**
 * Leg problems: all legs down is an error, some legs down a warning (redundancy is lost, audio is
 * fine).
 */
function legReasons(
  legs: Legs<{ up?: boolean }> | undefined,
  allDown: string,
): Reason[] {
  const present = legsOf(legs);
  const down = present.filter((leg) => legs?.[leg]?.up === false);
  if (present.length > 0 && down.length === present.length) {
    return [{ level: "error", text: allDown }];
  }
  return down.map((leg) => ({ level: "warn", text: `${leg} leg down` }));
}

export function senderStatus(
  sender: Stream<SenderStats> | undefined,
  now: number,
): Assessment {
  if (!sender?.running) {
    return {
      level: "neutral",
      reasons: [{ level: "neutral", text: "not running" }],
    };
  }
  const stats = sender.stats;
  const reasons = legReasons(stats?.legs, "not sending on any leg");
  if (recent(stats?.rejectedPeriods, now)) {
    reasons.push({ level: "error", text: "audio periods rejected" });
  }
  if (recent(stats?.gaps, now)) {
    reasons.push({ level: "error", text: "audio interrupted" });
  }
  if (recent(stats?.discardedPackets, now)) {
    reasons.push({ level: "error", text: "packets discarded" });
  }
  for (const leg of legsOf(stats?.legs)) {
    const legStats = stats?.legs?.[leg];
    // a leg that is down is reported as such
    if (legStats?.up === false) {
      continue;
    }
    if (
      recent(legStats?.droppedPackets, now) ||
      recent(legStats?.failedPackets, now)
    ) {
      reasons.push({ level: "warn", text: `packets dropped on ${leg} leg` });
    }
  }
  if (sender.addressConflicts?.length) {
    reasons.push({ level: "warn", text: "multicast address conflict" });
  }
  return assess(reasons);
}

export function receiverStatus(
  receiver: Stream<ReceiverStats> | undefined,
  now: number,
): Assessment {
  if (!receiver?.running) {
    return {
      level: "neutral",
      reasons: [{ level: "neutral", text: "not running" }],
    };
  }
  const stats = receiver.stats;
  const down = legsOf(stats?.legs).filter(
    (leg) => stats?.legs?.[leg]?.up === false,
  );
  // a stream the sender ended on purpose (RTCP BYE) is not a fault
  if (
    down.length > 0 &&
    down.length === legsOf(stats?.legs).length &&
    down.every((leg) => stats?.legs?.[leg]?.sender?.ended)
  ) {
    return assess([{ level: "warn", text: "sender ended the stream" }]);
  }
  const reasons = legReasons(stats?.legs, "no packets received");
  if (stats?.muted) {
    reasons.push({ level: "error", text: "muted" });
  }
  if (recent(stats?.lostPackets, now)) {
    reasons.push({ level: "error", text: "packets lost" });
  }
  if (recent(stats?.latePackets, now)) {
    reasons.push({ level: "error", text: "packets too late" });
  }
  const required = stats?.requiredLinkOffset?.millis;
  const configured = receiver.config?.linkOffset;
  if (required != null && configured != null && required > configured) {
    reasons.push({
      level: "error",
      text: `link offset too small (needs ${required.toFixed(1)} ms)`,
    });
  }
  // a packet cannot arrive before its timestamp unless the sender's clock or timestamps are ahead
  const delay = stats?.delay?.millis;
  if (delay != null && delay < 0) {
    reasons.push({
      level: "warn",
      text: `packets arrive ${(-delay).toFixed(2)} ms before their timestamps`,
    });
  }
  const redundant = legsOf(stats?.legs).length > 1;
  for (const leg of redundant ? legsOf(stats?.legs) : []) {
    const legStats = stats?.legs?.[leg];
    if (legStats?.up === false) {
      continue;
    }
    if (
      recent(legStats?.lostPackets, now) ||
      recent(legStats?.latePackets, now)
    ) {
      reasons.push({ level: "warn", text: `packets lost on ${leg} leg` });
    }
  }
  return assess(reasons);
}

export function clockStatus(clock: ClockStatus): Assessment {
  switch (clock.mode) {
    case undefined:
      return {
        level: "neutral",
        reasons: [{ level: "neutral", text: "not running" }],
      };
    case "system":
      return { level: "ok", reasons: [] };
    case "statime":
      if (!clock.ptp?.available) {
        return assess([
          {
            level: "warn",
            text: `PTP status unavailable: ${clock.ptp?.unavailableReason ?? "unknown"}`,
          },
        ]);
      }
      if (!clock.ptp.gmPresent) {
        return assess([{ level: "warn", text: "no PTP grandmaster" }]);
      }
      return { level: "ok", reasons: [] };
  }

  const reasons: Reason[] = [];
  const legs = legsOf(clock.legs);
  if (clock.followedLeg == null) {
    reasons.push({
      level: "error",
      text: "no usable PHC, running on the last estimate",
    });
  } else if (clock.followedLeg === "secondary") {
    reasons.push({ level: "warn", text: "following the secondary PHC" });
  }
  for (const leg of legs) {
    const status = clock.legs?.[leg];
    if (status?.usable === false && leg !== clock.followedLeg) {
      reasons.push({
        level: "warn",
        text: `${leg} PHC unusable: ${status.unusableReason ?? "unknown reason"}`,
      });
    }
  }
  return assess(reasons);
}

/**
 * The audio device: missing while the virtual sound card runs is an error; recent xruns or cycles
 * that started more than a cycle late are warnings (applications or receivers may have dropped
 * audio).
 */
export function deviceStatus(
  device: DeviceStatus,
  running: boolean,
  now: number,
): Assessment {
  if (device.info == null) {
    return running
      ? {
          level: "error",
          reasons: [{ level: "error", text: "audio device not open" }],
        }
      : {
          level: "neutral",
          reasons: [{ level: "neutral", text: "not running" }],
        };
  }
  const reasons: Reason[] = [];
  for (const [direction, stream] of Object.entries(device.streams ?? {})) {
    if (recent(stream?.xruns, now)) {
      reasons.push({ level: "warn", text: `${direction} xrun` });
    }
  }
  if (recent(device.timing?.lateCycles, now)) {
    reasons.push({ level: "warn", text: "late cycles" });
  }
  return assess(reasons);
}
