import { For, Show } from "solid-js";
import { now, type EventCount, type Leg, type Legs } from "../monitoring";
import { legsOf, recent, type Level } from "../status";

export function StatusDot(props: { level: Level; title?: string }) {
  return <span class={`status-dot ${props.level}`} title={props.title} />;
}

const legNames: Record<Leg, string> = { primary: "P", secondary: "S" };

/** One dot per leg: up, down, or unknown. */
export function LegBadges(props: { legs: Legs<{ up?: boolean }> | undefined }) {
  return (
    <span class="leg-badges">
      <For each={legsOf(props.legs)}>
        {(leg) => {
          const up = () => props.legs?.[leg]?.up;
          const level = (): Level =>
            up() === true ? "ok" : up() === false ? "error" : "neutral";
          return (
            <span class="leg-badge" title={`${leg} leg ${up() === false ? "down" : up() ? "up" : "unknown"}`}>
              {legNames[leg]}
              <StatusDot level={level()} />
            </span>
          );
        }}
      </For>
    </span>
  );
}

/** A duration in ms as a short human-readable text. */
export function formatAgo(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s} s`;
  const min = Math.round(s / 60);
  if (min < 60) return `${min} min`;
  const h = Math.round(min / 60);
  if (h < 48) return `${h} h`;
  return `${Math.round(h / 24)} d`;
}

const numberFormat = new Intl.NumberFormat();

export function formatCount(n: number | undefined): string {
  return n == null ? "–" : numberFormat.format(n);
}

/** A counter as `count · <time> ago`, highlighted while it changed recently. */
export function Counter(props: { events: EventCount | undefined }) {
  return (
    <span class="counter" classList={{ recent: recent(props.events, now()) }}>
      {formatCount(props.events?.count ?? 0)}
      <Show when={props.events?.last}>
        {(last) => <span class="ago"> · {formatAgo(now() - last())} ago</span>}
      </Show>
    </span>
  );
}
