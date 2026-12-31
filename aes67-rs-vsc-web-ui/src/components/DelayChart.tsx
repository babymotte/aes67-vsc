/*
 * The packet delays of a receiver as a histogram, in relation to its link offset.
 */
import { createMemo, createSignal, For, Index, onCleanup, onMount, Show } from "solid-js";
import { createStore } from "solid-js/store";
import type { DelayHistogram } from "../monitoring";
import { now } from "../monitoring";
import type { Level } from "../status";
import { Labeled } from "./DetailsTable";
import { formatAgo, formatCount } from "./Status";

const HEIGHT = 200;
const TOP = 20;
const BOTTOM = 36;
const LEFT = 48;
const RIGHT = 12;
/** The narrowest a bar may get, including the gap to the next one, in px. */
const MIN_BAR = 6;
/** Delays above this share of the link offset leave little margin. */
const CLOSE = 0.8;
/** Tolerance for comparing times in ms, far below the duration of a frame. */
const EPSILON = 1e-6;

/** What had been counted when the user last reset a receiver's chart, by receiver ID. */
const [resets, setResets] = createStore<
  Record<string, { at: number; histogram: DelayHistogram } | undefined>
>({});

/** What has been counted since `base`. */
function since(
  histogram: DelayHistogram,
  base: DelayHistogram | undefined,
): DelayHistogram {
  // counting started over in the meantime
  if (base == null || base.started !== histogram.started) {
    return histogram;
  }
  const before = new Map(base.bins);
  return {
    ...histogram,
    bins: histogram.bins
      .map(([bin, count]): [number, number] => [
        bin,
        count - (before.get(bin) ?? 0),
      ])
      .filter(([, count]) => count > 0),
    early: histogram.early - base.early,
    beyond: histogram.beyond - base.beyond,
    unmeasured: histogram.unmeasured - base.unmeasured,
    sumMs: histogram.sumMs - base.sumMs,
  };
}

type Bar = { x: number; width: number; count: number; level: Level; text: string };

/** A round step that divides `range` into about `count` parts. */
function niceStep(range: number, count: number): number {
  const rough = range / Math.max(count, 1);
  const magnitude = 10 ** Math.floor(Math.log10(rough));
  const step = [1, 2, 5, 10].find((it) => it * magnitude >= rough) ?? 10;
  return step * magnitude;
}

const ms = (value: number) => `${Number(value.toFixed(2))} ms`;

const compact = new Intl.NumberFormat("en", { notation: "compact" });

export default function DelayChart(props: {
  id: string;
  histogram: DelayHistogram;
  linkOffset: number | undefined;
  needed: number | undefined;
}) {
  let plot: HTMLDivElement | undefined;
  const [width, setWidth] = createSignal(600);
  const [hovered, setHovered] = createSignal<number | null>(null);
  onMount(() => {
    const observer = new ResizeObserver(([entry]) =>
      setWidth(Math.max(entry.contentRect.width, 240)),
    );
    if (plot) {
      observer.observe(plot);
    }
    onCleanup(() => observer.disconnect());
  });

  const reset = () => {
    const it = resets[props.id];
    return it?.histogram.started === props.histogram.started ? it : undefined;
  };
  const data = createMemo(() => since(props.histogram, reset()?.histogram));
  const total = () =>
    data().bins.reduce((sum, [, count]) => sum + count, 0) +
    data().early +
    data().beyond;
  const linkOffset = () => props.linkOffset ?? 0;
  const isLate = (bin: number) =>
    bin * data().binMs >= linkOffset() - EPSILON;
  const late = () =>
    data().bins.reduce((sum, [bin, count]) => sum + (isLate(bin) ? count : 0), 0) +
    data().beyond;
  const average = () => (total() > 0 ? ms(data().sumMs / total()) : "–");
  const lastBin = () => (Math.max(...data().bins.map(([bin]) => bin)) + 1) * data().binMs;
  const peak = () => {
    if (data().beyond > 0) {
      return "more than 100 ms";
    }
    return data().bins.length > 0 ? `≤ ${ms(lastBin())}` : "–";
  };
  const latePercent = () => {
    const percent = (late() / Math.max(total(), 1)) * 100;
    return percent > 0 && percent < 0.001 ? "< 0.001" : `${Number(percent.toFixed(3))}`;
  };

  // The axis depends on the link offset only, so that it stands still. Whatever does not fit is counted
  // in a bar of its own at either end.
  const layout = createMemo(() => {
    const { bins, binMs, early, beyond } = data();
    const right = width() - RIGHT;
    const wanted = Math.max(linkOffset() * 1.5, 10 * binMs);
    // slots before and after the axis: earlier and later packets
    const slots = Math.max(1, Math.floor((right - LEFT) / MIN_BAR) - 4);
    const perBar = Math.max(1, Math.ceil(wanted / binMs / slots - EPSILON));
    const bars = Math.ceil(wanted / binMs / perBar - EPSILON);
    const barWidth = (right - LEFT) / (bars + 4);
    const axisStart = LEFT + 2 * barWidth;
    const barMs = perBar * binMs;
    const counts = new Array<number>(bars).fill(0);
    const levels = new Array<Level>(bars).fill("ok");
    let later = beyond;
    let laterIsLate = beyond > 0;
    for (const [bin, count] of bins) {
      const bar = Math.floor(bin / perBar);
      if (bar >= bars) {
        later += count;
        laterIsLate ||= isLate(bin);
        continue;
      }
      counts[bar] += count;
      if (isLate(bin)) {
        levels[bar] = "error";
      } else if (
        levels[bar] === "ok" &&
        (bin + 1) * binMs > linkOffset() * CLOSE + EPSILON
      ) {
        levels[bar] = "warn";
      }
    }
    const result: Bar[] = counts.map((count, i) => ({
      x: axisStart + i * barWidth,
      width: barWidth,
      count,
      level: levels[i],
      text: `${ms(i * barMs)} – ${ms((i + 1) * barMs)}`,
    }));
    result.unshift({
      x: LEFT,
      width: 1.5 * barWidth,
      count: early,
      level: "warn",
      text: "before their timestamps",
    });
    result.push({
      x: right - 1.5 * barWidth,
      width: 1.5 * barWidth,
      count: later,
      level: laterIsLate ? "error" : "ok",
      text: `more than ${ms(bars * barMs)}`,
    });
    const axisMs = bars * barMs;
    return {
      bars: result,
      axisMs,
      x: (value: number) => axisStart + (value / barMs) * barWidth,
      later,
    };
  });

  const ticks = () => {
    const { axisMs, later, x } = layout();
    const step = niceStep(axisMs, (width() - LEFT) / 70);
    // leave room for the label of the last bar
    const end = later > 0 ? width() - RIGHT - 50 : width();
    return Array.from(
      { length: Math.floor(axisMs / step + EPSILON) + 1 },
      (_, i) => i * step,
    ).filter((tick) => x(tick) < end);
  };

  // logarithmic, a single packet must be visible next to thousands
  const decades = () =>
    Math.max(
      1,
      Math.ceil(Math.log10(Math.max(1, ...layout().bars.map((it) => it.count)))),
    );
  const baseline = HEIGHT - BOTTOM;
  /** Zero is on the baseline, one a little above it. */
  const y = (count: number) =>
    baseline -
    ((Math.log10(count) + 0.4) / (decades() + 0.4)) * (baseline - TOP);

  /** A bar with a rounded top. */
  const barPath = (bar: Bar) => {
    const w = Math.max(bar.width - 2, 1);
    const x = bar.x + 1;
    const top = y(bar.count);
    const r = Math.min(4, w / 2, baseline - top);
    return `M${x},${baseline}V${top + r}q0,${-r} ${r},${-r}h${w - 2 * r}q${r},0 ${r},${r}V${baseline}Z`;
  };

  const markers = () => {
    const { x, axisMs } = layout();
    const needed = props.needed;
    return {
      linkOffset: props.linkOffset == null ? null : x(props.linkOffset),
      needed: needed == null || needed > axisMs ? null : x(needed),
    };
  };
  const hoveredBar = () => {
    const index = hovered();
    return index == null ? undefined : layout().bars[index];
  };

  return (
    <div class="card delay-chart">
      <header>
        <h3>Packet delay</h3>
        <span class="level-neutral">
          {reset()
            ? `since reset ${formatAgo(now() - reset()!.at)} ago`
            : `for ${formatAgo(now() - props.histogram.started)}`}
        </span>
        <button
          title="Start a new measurement, in this browser only"
          onClick={() =>
            setResets(props.id, { at: Date.now(), histogram: props.histogram })
          }
        >
          Reset
        </button>
      </header>
      <div class="figures">
        <div>
          <span>Average</span> {average()}
        </div>
        <div>
          <span>Peak</span> {peak()}
        </div>
        <div title="Packets with a longer delay than the link offset configured now">
          <span>Above link offset</span> {formatCount(late())} of{" "}
          {formatCount(total())} ({latePercent()} %)
        </div>
        <Show when={data().unmeasured > 0}>
          <div
            class="level-warn"
            title="Packets that were received while the monitoring was overloaded. They may have been late."
          >
            {formatCount(data().unmeasured)} not measured
          </div>
        </Show>
      </div>
      <div class="plot" ref={plot}>
        <svg
          width={width()}
          height={HEIGHT}
          role="img"
          aria-label={`Histogram of packet delays: average ${average()}, peak ${peak()}, ${late()} of ${total()} packets above the link offset`}
        >
          <For each={Array.from({ length: decades() + 1 }, (_, i) => 10 ** i)}>
            {(count) => (
              <>
                <line
                  class="grid"
                  x1={LEFT}
                  x2={width() - RIGHT}
                  y1={y(count)}
                  y2={y(count)}
                />
                <text x={LEFT - 6} y={y(count) + 4} text-anchor="end">
                  {compact.format(count)}
                </text>
              </>
            )}
          </For>
          <line
            class="grid"
            x1={LEFT}
            x2={width() - RIGHT}
            y1={baseline}
            y2={baseline}
          />
          <For each={ticks()}>
            {(tick) => (
              <text
                x={layout().x(tick)}
                y={baseline + 16}
                text-anchor="middle"
              >
                {Number(tick.toFixed(2))}
              </text>
            )}
          </For>
          <Show when={layout().later > 0}>
            <text x={width() - RIGHT} y={baseline + 16} text-anchor="end">
              &gt; {Number(layout().axisMs.toFixed(2))}
            </text>
          </Show>
          <text x={(LEFT + width() - RIGHT) / 2} y={HEIGHT - 4} text-anchor="middle">
            Delay in ms (packets, logarithmic)
          </text>
          <For each={layout().bars.filter((it) => it.count > 0)}>
            {(bar) => <path class={`bar ${bar.level}`} d={barPath(bar)} />}
          </For>
          <Show when={markers().needed}>
            {(x) => (
              <line class="needed" x1={x()} x2={x()} y1={TOP} y2={baseline} />
            )}
          </Show>
          <Show when={markers().linkOffset}>
            {(x) => (
              <>
                <line
                  class="link-offset"
                  x1={x()}
                  x2={x()}
                  y1={TOP - 4}
                  y2={baseline}
                />
                <text x={x()} y={TOP - 8} text-anchor="middle">
                  link offset {ms(linkOffset())}
                </text>
              </>
            )}
          </Show>
          <Index each={layout().bars}>
            {(bar, i) => (
              <rect
                class="hit"
                x={bar().x}
                y={TOP}
                width={bar().width}
                height={baseline - TOP}
                onMouseEnter={() => setHovered(i)}
                onMouseLeave={() => setHovered(null)}
              />
            )}
          </Index>
        </svg>
        <Show when={hoveredBar()}>
          {(bar) => (
            <div
              class="tooltip"
              style={{
                left: `${Math.min(Math.max(bar().x + bar().width / 2, 110), width() - 110)}px`,
              }}
            >
              {bar().text}: {formatCount(bar().count)}
            </div>
          )}
        </Show>
      </div>
      <div class="legend">
        <Labeled level="ok">in time</Labeled>
        <Labeled level="warn">close to the link offset, or early</Labeled>
        <Labeled level="error">late</Labeled>
        <span>
          Dashed line: link offset needed recently
          {props.needed == null ? "" : ` (${ms(props.needed)})`}
        </span>
      </div>
    </div>
  );
}
