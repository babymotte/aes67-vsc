import { For, Match, Show, Switch, type JSX } from "solid-js";
import { monitoring, type Leg, type PhcLegStatus } from "../../monitoring";
import { clockStatus, legsOf, type Level } from "../../status";
import { Counter, StatusDot } from "../Status";

const fixed = (value: number | null | undefined, digits: number, unit: string) =>
  value == null ? "–" : `${value.toFixed(digits)} ${unit}`;

const integer = (value: number | null | undefined, unit: string) =>
  value == null ? "–" : `${value} ${unit}`;

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <tr>
      <th>{props.label}</th>
      {props.children}
    </tr>
  );
}

/** One column per leg, `value` renders a leg's cell. */
function LegRow(props: {
  label: string;
  legs: Leg[];
  value: (status: PhcLegStatus | undefined) => JSX.Element;
}) {
  return (
    <Row label={props.label}>
      <For each={props.legs}>
        {(leg) => <td>{props.value(monitoring.clock.legs?.[leg])}</td>}
      </For>
    </Row>
  );
}

function usability(status: PhcLegStatus | undefined): JSX.Element {
  const level: Level = status?.usable ? "ok" : "error";
  return (
    <span class="icon-label" style={{ "justify-content": "start" }}>
      <StatusDot level={level} />
      {status?.usable ? "usable" : (status?.unusableReason ?? "unusable")}
    </span>
  );
}

function link(status: PhcLegStatus | undefined): JSX.Element {
  const up = status?.linkUp;
  return up == null ? "unknown" : up ? "up" : "down";
}

function PhcDetails() {
  const legs = () => legsOf(monitoring.clock.legs);
  const status = () => clockStatus(monitoring.clock);
  return (
    <>
      <div class="card">
        <table class="details-table">
          <tbody>
            <Row label="Status">
              <td>
                <span class="icon-label" style={{ "justify-content": "start" }}>
                  <StatusDot level={status().level} />
                  <Show when={status().reasons.length > 0} fallback="ok">
                    {status()
                      .reasons.map((it) => it.text)
                      .join(", ")}
                  </Show>
                </span>
              </td>
            </Row>
            <Row label="Following">
              <td>{monitoring.clock.followedLeg ?? "no PHC (holdover)"}</td>
            </Row>
            <Show when={legs().length > 1}>
              <Row label="Difference between PHCs">
                <td>{integer(monitoring.clock.legDifferenceNs, "ns")}</td>
              </Row>
              <Row label="Failovers">
                <td>
                  <Counter events={monitoring.clock.failovers} />
                </td>
              </Row>
              <Show when={monitoring.clock.lastFailover}>
                {(failover) => (
                  <Row label="Last failover">
                    <td>
                      {failover().from} → {failover().to}, time changed by{" "}
                      {integer(failover().timeChangeNs, "ns")}
                    </td>
                  </Row>
                )}
              </Show>
            </Show>
          </tbody>
        </table>
      </div>
      <div class="card">
        <table class="details-table">
          <thead>
            <tr>
              <th />
              <For each={legs()}>{(leg) => <th>{leg}</th>}</For>
            </tr>
          </thead>
          <tbody>
            <LegRow label="Interface" legs={legs()} value={(s) => s?.interface ?? "–"} />
            <LegRow label="PHC" legs={legs()} value={(s) => s?.device ?? "–"} />
            <LegRow label="Link" legs={legs()} value={link} />
            <LegRow label="Usable" legs={legs()} value={usability} />
            <LegRow
              label="Frequency offset"
              legs={legs()}
              value={(s) => fixed(s?.frequencyOffsetPpm, 3, "ppm")}
            />
            <tr>
              <th colSpan={legs().length + 1}>
                <h3 style={{ margin: "0.6em 0 0" }}>ptp4l</h3>
              </th>
            </tr>
            <LegRow
              label="Status"
              legs={legs()}
              value={(s) =>
                s?.ptp?.available
                  ? (s.ptp.portState ?? "unknown")
                  : `unavailable: ${s?.ptp?.unavailableReason ?? "unknown"}`
              }
            />
            <LegRow
              label="Grandmaster"
              legs={legs()}
              value={(s) => s?.ptp?.grandmaster ?? "none"}
            />
            <LegRow
              label="Offset from master"
              legs={legs()}
              value={(s) => integer(s?.ptp?.offsetFromMasterNs, "ns")}
            />
            <LegRow
              label="Mean path delay"
              legs={legs()}
              value={(s) => fixed(s?.ptp?.meanPathDelayNs, 0, "ns")}
            />
            <LegRow
              label="Steps removed"
              legs={legs()}
              value={(s) => s?.ptp?.stepsRemoved ?? "–"}
            />
          </tbody>
        </table>
      </div>
    </>
  );
}

export default function Clock() {
  return (
    <div class="page">
      <Switch>
        <Match when={monitoring.clock.mode == null}>
          <div class="card">The virtual sound card is not running.</div>
        </Match>
        <Match when={monitoring.clock.mode === "system"}>
          <div class="card">The media clock follows the system clock.</div>
        </Match>
        <Match when={monitoring.clock.mode === "statime"}>
          <div class="card">The media clock follows the internal PTP client.</div>
        </Match>
        <Match when={monitoring.clock.mode === "phc"}>
          <PhcDetails />
        </Match>
      </Switch>
    </div>
  );
}
