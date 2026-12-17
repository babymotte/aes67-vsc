/*
 * The routing matrix: which receiver channel fills each device input, and which device output each
 * sender channel takes, each on a tab of its own. It is patching only, nothing is mixed: a device input has at most one
 * source, a sender channel at most one device output. One device output may feed any number of
 * sender channels, and one receiver channel any number of device inputs.
 *
 * Receivers and senders are patched to free device channels automatically when they start; this
 * page changes that. The management agent keeps the routing in `<app>/config/routing`.
 */
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Match,
  Show,
  Switch,
} from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import { setInputSource, setSenderOutput } from "../../api";
import { appName } from "../../vscState";
import { monitoring } from "../../monitoring";
import { showError } from "../../notifications";
import { createWbSignal } from "../../utils";
import { pSubscribe, subscribe } from "../../worterbuch";

const DEFAULT_DEVICE_CHANNELS = 64;

type ReceiverChannel = { receiver: number; channel: number };

type Routing = {
  inputs: (ReceiverChannel | null)[];
  senders: Record<string, (number | null)[]>;
};

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

/** A configured stream as the matrix shows it: one column per channel. */
type Stream = { id: string; name: string; labels: string[] };

/** Values of keys like `<app>/config/<kind>/<id>/<leaf>`, by ID. */
function byId<T>(aggregated: Map<string, T>): Record<string, T> {
  const result: Record<string, T> = {};
  for (const [key, value] of aggregated) {
    result[key.split("/")[3]] = value;
  }
  return result;
}

/** The configured streams of one kind with their channel labels, sorted by name. */
function configuredStreams(kind: "tx" | "rx") {
  const [channels, setChannels] = createStore<Record<string, number>>({});
  const [labels, setLabels] = createStore<Record<string, string[]>>({});
  createEffect(() => {
    const app = appName();
    if (!app) {
      return;
    }
    pSubscribe<number>(`${app}/config/${kind}/?/channels`, (agg) =>
      setChannels(reconcile(byId(agg))),
    );
    pSubscribe<string[]>(`${app}/config/${kind}/?/channelLabels`, (agg) =>
      setLabels(reconcile(byId(agg))),
    );
  });
  return createMemo<Stream[]>(() =>
    Object.entries(monitoring.configured[kind])
      .map(([id, name]) => {
        const count = channels[id] ?? 0;
        const given = labels[id] ?? [];
        return {
          id,
          name: name?.trim() ? name : id,
          labels: Array.from(
            { length: count },
            (_, i) => given[i]?.trim() || `${i + 1}`,
          ),
        };
      })
      .filter((s) => s.labels.length > 0)
      .sort(
        (a, b) => collator.compare(a.name, b.name) || a.id.localeCompare(b.id),
      ),
  );
}

/**
 * A crosspoint matrix with one row per device channel and one column per stream channel, grouped by
 * stream. `patched` tells whether a crosspoint is connected; clicking it calls `toggle`.
 */
function Matrix(props: {
  title: string;
  deviceLabel: string;
  devicePrefix: string;
  deviceChannels: number;
  streams: Stream[];
  emptyText: string;
  patched: (device: number, stream: string, channel: number) => boolean;
  toggle: (device: number, stream: string, channel: number) => void;
}) {
  const rows = createMemo(() =>
    Array.from({ length: props.deviceChannels }, (_, i) => i),
  );
  // highlights the row and column of the crosspoint under the pointer
  const [hover, setHover] = createSignal<{
    row: number;
    column: string;
  } | null>(null);
  const column = (stream: string, channel: number) => `${stream}/${channel}`;

  return (
    <div class="card routing-card">
      <h3>{props.title}</h3>
      <Show
        when={props.streams.length > 0}
        fallback={<div class="empty">{props.emptyText}</div>}
      >
        <div class="routing-scroll" onMouseLeave={() => setHover(null)}>
          <table class="routing-matrix">
            <thead>
              <tr>
                <th class="corner" rowSpan={2}>
                  {props.deviceLabel}
                </th>
                <For each={props.streams}>
                  {(stream) => (
                    <th
                      class="stream-name"
                      colSpan={stream.labels.length}
                      title={stream.name}
                    >
                      <span>{stream.name}</span>
                    </th>
                  )}
                </For>
              </tr>
              <tr>
                <For each={props.streams}>
                  {(stream) => (
                    <For each={stream.labels}>
                      {(label, ch) => (
                        <th
                          class="channel-name"
                          classList={{
                            first: ch() === 0,
                            hover: hover()?.column === column(stream.id, ch()),
                          }}
                          title={`${stream.name}: ${label}`}
                        >
                          <span>{label}</span>
                        </th>
                      )}
                    </For>
                  )}
                </For>
              </tr>
            </thead>
            <tbody>
              <For each={rows()}>
                {(row) => (
                  <tr>
                    <th
                      class="device-channel"
                      classList={{ hover: hover()?.row === row }}
                    >
                      {props.devicePrefix} {row + 1}
                    </th>
                    <For each={props.streams}>
                      {(stream) => (
                        <For each={stream.labels}>
                          {(label, ch) => (
                            <td
                              classList={{
                                first: ch() === 0,
                                patched: props.patched(row, stream.id, ch()),
                                hover:
                                  hover()?.row === row ||
                                  hover()?.column === column(stream.id, ch()),
                              }}
                              title={`${props.devicePrefix} ${row + 1} ↔ ${stream.name}: ${label}`}
                              onMouseEnter={() =>
                                setHover({
                                  row,
                                  column: column(stream.id, ch()),
                                })
                              }
                              onClick={() => props.toggle(row, stream.id, ch())}
                            />
                          )}
                        </For>
                      )}
                    </For>
                  </tr>
                )}
              </For>
            </tbody>
          </table>
        </div>
      </Show>
    </div>
  );
}

export default function RoutingPage() {
  const [routing, setRouting] = createStore<Routing>({
    inputs: [],
    senders: {},
  });
  createEffect(() => {
    const app = appName();
    if (app) {
      subscribe<Routing>(
        `${app}/config/routing`,
        (state) =>
          setRouting(reconcile(state.value ?? { inputs: [], senders: {} })),
        false,
      );
    }
  });

  const [inputs] = createWbSignal<number, number>(
    "/config/device/inputs",
    DEFAULT_DEVICE_CHANNELS,
  );
  const [outputs] = createWbSignal<number, number>(
    "/config/device/outputs",
    DEFAULT_DEVICE_CHANNELS,
  );

  const receivers = configuredStreams("rx");
  const senders = configuredStreams("tx");

  const inputPatched = (input: number, receiver: string, channel: number) => {
    const source = routing.inputs[input];
    return (
      source != null &&
      String(source.receiver) === receiver &&
      source.channel === channel
    );
  };
  const toggleInput = (input: number, receiver: string, channel: number) => {
    const source = inputPatched(input, receiver, channel)
      ? null
      : { receiver: Number(receiver), channel };
    setInputSource(input, source).catch((err) =>
      showError(`Could not patch input ${input + 1}`, err),
    );
  };

  const outputPatched = (output: number, sender: string, channel: number) =>
    routing.senders[sender]?.[channel] === output;
  const toggleOutput = (output: number, sender: string, channel: number) => {
    const target = outputPatched(output, sender, channel) ? null : output;
    setSenderOutput(Number(sender), channel, target).catch((err) =>
      showError(`Could not patch output ${output + 1}`, err),
    );
  };

  const [tab, setTab] = createSignal<"inputs" | "outputs">("inputs");

  return (
    <div class="tab-content">
      <div class="sub-menu">
        <ul>
          <li
            classList={{ selected: tab() === "inputs" }}
            onClick={() => setTab("inputs")}
          >
            Inputs
          </li>
          <li
            classList={{ selected: tab() === "outputs" }}
            onClick={() => setTab("outputs")}
          >
            Outputs
          </li>
        </ul>
      </div>
      <div class="page routing-page">
        <p class="routing-hint">
          Streams are patched to free device channels when they start. Click a
          crosspoint to connect or disconnect it: each device input takes one
          receiver channel, each sender channel takes one device output.
        </p>
        <Switch>
          <Match when={tab() === "inputs"}>
            <Matrix
              title="Receivers → Device Inputs"
              deviceLabel="Input"
              devicePrefix="In"
              deviceChannels={inputs()}
              streams={receivers()}
              emptyText="No receivers are configured."
              patched={inputPatched}
              toggle={toggleInput}
            />
          </Match>
          <Match when={tab() === "outputs"}>
            <Matrix
              title="Device Outputs → Senders"
              deviceLabel="Output"
              devicePrefix="Out"
              deviceChannels={outputs()}
              streams={senders()}
              emptyText="No senders are configured."
              patched={outputPatched}
              toggle={toggleOutput}
            />
          </Match>
        </Switch>
      </div>
    </div>
  );
}
