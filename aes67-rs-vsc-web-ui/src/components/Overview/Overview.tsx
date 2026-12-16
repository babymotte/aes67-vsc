import { For, Show } from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  monitoring,
  now,
  type ClockStatus,
  type ReceiverStats,
  type SenderStats,
  type Stream,
} from "../../monitoring";
import {
  clockStatus,
  legsOf,
  receiverStatus,
  senderStatus,
  type Assessment,
} from "../../status";
import { LegBadges, StatusDot } from "../Status";
import { running } from "../../vscState";
import Device from "./Device";

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

/** All configured streams and those that are running, sorted by name. */
function streams<S>(
  configured: Record<string, string>,
  published: Record<string, Stream<S>>,
): { id: string; name: string; stream: Stream<S> | undefined }[] {
  const ids = new Set([...Object.keys(configured), ...Object.keys(published)]);
  return [...ids]
    .map((id) => ({
      id,
      name: published[id]?.label || configured[id] || id,
      stream: published[id],
    }))
    .sort((a, b) => collator.compare(a.name, b.name));
}

/** The clock in one line of words. */
function clockSummary(clock: ClockStatus): string {
  switch (clock.mode) {
    case undefined:
      return "–";
    case "system":
      return "System clock";
    case "statime":
      return "Internal PTP client";
  }
  const parts: string[] = [];
  const followed = clock.followedLeg;
  if (followed == null) {
    parts.push("PHC, no usable PHC (holdover)");
  } else {
    const iface = clock.legs?.[followed]?.interface;
    parts.push(`PHC, following ${followed}${iface ? ` (${iface})` : ""}`);
  }
  for (const leg of legsOf(clock.legs)) {
    if (leg === followed) {
      continue;
    }
    const status = clock.legs?.[leg];
    parts.push(
      status?.usable
        ? `${leg} usable`
        : `${leg}: ${status?.unusableReason ?? "unusable"}`,
    );
  }
  const failovers = clock.failovers?.count ?? 0;
  if (failovers > 0) {
    parts.push(`${failovers} failover${failovers === 1 ? "" : "s"}`);
  }
  return parts.join(" · ");
}

function Tile<S extends { legs?: object }>(props: {
  name: string;
  stream: Stream<S> | undefined;
  status: Assessment;
  onClick: () => void;
}) {
  const reason = () =>
    props.status.reasons.find((it) => it.level !== "ok")?.text;
  return (
    <div class={`card tile ${props.status.level}`} onClick={props.onClick}>
      <div class="name" title={props.name}>
        <StatusDot level={props.status.level} />
        {props.name}
      </div>
      <Show when={props.stream?.running}>
        <LegBadges legs={props.stream?.stats?.legs} />
      </Show>
      <Show when={reason()}>
        <div class={`reason level-${props.status.level}`}>{reason()}</div>
      </Show>
    </div>
  );
}

function Tiles<S extends { legs?: object }>(props: {
  title: string;
  items: { id: string; name: string; stream: Stream<S> | undefined }[];
  status: (stream: Stream<S> | undefined) => Assessment;
  open: (id: string) => void;
}) {
  return (
    <section>
      <h2>{props.title}</h2>
      <Show
        when={props.items.length > 0}
        fallback={<div class="empty">None configured</div>}
      >
        <div class="tiles">
          <For each={props.items}>
            {(item) => (
              <Tile
                name={item.name}
                stream={item.stream}
                status={props.status(item.stream)}
                onClick={() => props.open(item.id)}
              />
            )}
          </For>
        </div>
      </Show>
    </section>
  );
}

export default function Overview() {
  const navigate = useNavigate();
  const clock = () => clockStatus(monitoring.clock);

  return (
    <div class="overview">
      <Show
        when={running()}
        fallback={
          <div class="card">
            The virtual sound card is not running. It can be started on the{" "}
            <a href="/config" onClick={(e) => { e.preventDefault(); navigate("/config"); }}>
              Config
            </a>{" "}
            page.
          </div>
        }
      >
        <section>
          <h2>Clock</h2>
          <div class="card clock-line" onClick={() => navigate("/clock")}>
            <StatusDot level={clock().level} />
            <span>{clockSummary(monitoring.clock)}</span>
          </div>
        </section>
        <Device />
      </Show>
      <div class="tiles-columns">
        <Tiles<SenderStats>
          title="Senders"
          items={streams(monitoring.configured.tx, monitoring.tx)}
          status={(stream) => senderStatus(stream, now())}
          open={(id) => navigate(`/tx/${id}`)}
        />
        <Tiles<ReceiverStats>
          title="Receivers"
          items={streams(monitoring.configured.rx, monitoring.rx)}
          status={(stream) => receiverStatus(stream, now())}
          open={(id) => navigate(`/rx/${id}`)}
        />
      </div>
    </div>
  );
}
