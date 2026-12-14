import { Match, Show, Switch, type JSX } from "solid-js";
import { monitoring, type Leg, type PhcLegStatus } from "../../monitoring";
import { clockStatus, legsOf } from "../../status";
import {
  fixed,
  integer,
  Labeled,
  LegHeader,
  LegRow,
  LegUp,
  Row,
  StatusRow,
} from "../DetailsTable";
import { Counter } from "../Status";

const leg = (l: Leg): PhcLegStatus | undefined => monitoring.clock.legs?.[l];

function usability(status: PhcLegStatus | undefined): JSX.Element {
  return (
    <Labeled level={status?.usable ? "ok" : "error"}>
      {status?.usable ? "usable" : (status?.unusableReason ?? "unusable")}
    </Labeled>
  );
}

function PhcDetails() {
  const legs = () => legsOf(monitoring.clock.legs);
  const status = () => clockStatus(monitoring.clock);
  return (
    <>
      <div class="card">
        <table class="details-table">
          <tbody>
            <StatusRow status={status()} />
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
          <LegHeader legs={legs()} />
          <tbody>
            <LegRow
              label="Interface"
              legs={legs()}
              cell={(l) => leg(l)?.interface ?? "–"}
            />
            <LegRow
              label="PHC"
              legs={legs()}
              cell={(l) => leg(l)?.device ?? "–"}
            />
            <LegRow
              label="Link"
              legs={legs()}
              cell={(l) => <LegUp up={leg(l)?.linkUp} />}
            />
            <LegRow
              label="Usable"
              legs={legs()}
              cell={(l) => usability(leg(l))}
            />
            <LegRow
              label="Frequency offset"
              legs={legs()}
              cell={(l) => fixed(leg(l)?.frequencyOffsetPpm, 3, "ppm")}
            />
            <tr>
              <th colSpan={legs().length + 1}>
                <h3 style={{ margin: "0.6em 0 0" }}>ptp4l</h3>
              </th>
            </tr>
            <LegRow
              label="Status"
              legs={legs()}
              cell={(l) =>
                leg(l)?.ptp?.available
                  ? (leg(l)?.ptp?.portState ?? "unknown")
                  : `unavailable: ${leg(l)?.ptp?.unavailableReason ?? "unknown"}`
              }
            />
            <LegRow
              label="Grandmaster"
              legs={legs()}
              cell={(l) => leg(l)?.ptp?.grandmaster ?? "none"}
            />
            <LegRow
              label="Offset from master"
              legs={legs()}
              cell={(l) => integer(leg(l)?.ptp?.offsetFromMasterNs, "ns")}
            />
            <LegRow
              label="Mean path delay"
              legs={legs()}
              cell={(l) => fixed(leg(l)?.ptp?.meanPathDelayNs, 0, "ns")}
            />
            <LegRow
              label="Steps removed"
              legs={legs()}
              cell={(l) => leg(l)?.ptp?.stepsRemoved ?? "–"}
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
          <div class="card">
            The media clock follows the internal PTP client.
          </div>
        </Match>
        <Match when={monitoring.clock.mode === "phc"}>
          <PhcDetails />
        </Match>
      </Switch>
    </div>
  );
}
