import { For, Show } from "solid-js";
import { monitoring, now, type DeviceStream } from "../../monitoring";
import { deviceStatus } from "../../status";
import { running } from "../../vscState";
import { Row, StatusRow } from "../DetailsTable";
import { Counter } from "../Status";

const directions: { key: "playback" | "capture"; label: string }[] = [
  { key: "playback", label: "Playback (to the network)" },
  { key: "capture", label: "Capture (from the network)" },
];

function frames(count: number | undefined, sampleRate: number | undefined) {
  if (count == null) return "–";
  if (!sampleRate) return `${count} frames`;
  return `${count} frames (${((count * 1000) / sampleRate).toFixed(1)} ms)`;
}

function StreamRows(props: { label: string; stream: DeviceStream }) {
  const sampleRate = () => monitoring.device.info?.sampleRate;
  const setUp = () => (props.stream.periodFrames ?? 0) > 0;
  return (
    <>
      <tr>
        <th colSpan={2}>
          <h3 style={{ margin: "0.6em 0 0" }}>{props.label}</h3>
        </th>
      </tr>
      <Row label="State">
        <td>{props.stream.state ?? "–"}</td>
      </Row>
      <Show when={setUp()}>
        <Row label="Period">
          <td>{frames(props.stream.periodFrames, sampleRate())}</td>
        </Row>
        <Row label="Buffer">
          <td>{frames(props.stream.bufferFrames, sampleRate())}</td>
        </Row>
      </Show>
      <Row label="Xruns">
        <td>
          <Counter events={props.stream.xruns} />
        </td>
      </Row>
    </>
  );
}

/** The audio device: what it is, how applications use it and how punctual its cycles are. */
export default function Device() {
  const info = () => monitoring.device.info;
  const status = () => deviceStatus(monitoring.device, running(), now());
  return (
    <section>
      <h2>Device</h2>
      <div class="card">
        <table class="details-table">
          <tbody>
            <StatusRow status={status()} />
            <Show when={info()}>
              {(info) => (
                <>
                  <Row label="Device">
                    <td>
                      {info().backend} · {info().name}
                    </td>
                  </Row>
                  <Row label="Channels">
                    <td>
                      {info().inputs} inputs · {info().outputs} outputs ·{" "}
                      {info().sampleRate} Hz
                    </td>
                  </Row>
                  <Show when={info().cycleFrames}>
                    <Row label="Tick">
                      <td>{frames(info().cycleFrames, info().sampleRate)}</td>
                    </Row>
                  </Show>
                </>
              )}
            </Show>
            <Show when={monitoring.device.timing}>
              {(timing) => (
                <>
                  <Row label="Late ticks">
                    <td>
                      <Counter events={timing().lateCycles} />
                    </td>
                  </Row>
                  <Row label="Latest tick (last second)">
                    <td>{timing().maxLateMicros ?? "–"} µs late</td>
                  </Row>
                </>
              )}
            </Show>
            <For each={directions}>
              {(direction) => (
                <Show when={monitoring.device.streams?.[direction.key]}>
                  {(stream) => (
                    <StreamRows label={direction.label} stream={stream()} />
                  )}
                </Show>
              )}
            </For>
          </tbody>
        </table>
      </div>
    </section>
  );
}
