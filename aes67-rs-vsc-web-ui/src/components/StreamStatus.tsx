/*
 * The status panels above the sender and receiver editors, see docs/design/web-ui.md.
 */
import { Show, type JSX } from "solid-js";
import {
  monitoring,
  now,
  type Duration,
  type ReceiverStats,
  type SenderStats,
  type Stream,
} from "../monitoring";
import { legsOf, receiverStatus, senderStatus } from "../status";
import {
  fixed,
  LegHeader,
  LegRow,
  LegUp,
  Row,
  StatusRow,
} from "./DetailsTable";
import { Counter, formatCount } from "./Status";

const duration = (value: Duration | undefined) =>
  value?.millis == null
    ? "–"
    : `${value.millis.toFixed(2)} ms (${formatCount(value.frames)} ${value.frames === 1 ? "frame" : "frames"})`;

/** The size of the packets of a stream, as sent or received. */
function PacketTimeRow(props: {
  stream: Stream<SenderStats | ReceiverStats> | undefined;
}) {
  const stats = () => props.stream?.stats;
  const text = () => {
    const frames = stats()?.ptimeFrames;
    if (!frames) {
      return "–";
    }
    const rate = props.stream?.config?.audioFormat?.sampleRate;
    const plural = frames === 1 ? "frame" : "frames";
    const time = rate
      ? `${Number(((frames * 1000) / rate).toFixed(3))} ms (${formatCount(frames)} ${plural})`
      : `${formatCount(frames)} ${plural}`;
    return `${time}, ${formatCount(stats()?.packetSize)} bytes`;
  };
  return (
    <Row label="Packet time">
      <td>{text()}</td>
    </Row>
  );
}

/** The stream as a whole on the left, its legs on the right. */
function Panel(props: {
  running: boolean | undefined;
  stream: JSX.Element;
  legs: JSX.Element;
}) {
  return (
    <div class="card stream-status">
      <Show when={props.running} fallback="Not running.">
        <table class="details-table">
          <tbody>{props.stream}</tbody>
        </table>
        {props.legs}
      </Show>
    </div>
  );
}

export function SenderStatus(props: { id: string }) {
  const sender = (): Stream<SenderStats> | undefined => monitoring.tx[props.id];
  const stats = () => sender()?.stats;
  const legs = () => legsOf(stats()?.legs);
  const leg = (l: "primary" | "secondary") => stats()?.legs?.[l];
  return (
    <Panel
      running={sender()?.running}
      stream={
        <>
          <StatusRow status={senderStatus(sender(), now())} />
          <PacketTimeRow stream={sender()} />
          <Row label="Transmit delay">
            <td>
              {fixed(stats()?.transmitDelay?.averageMs, 2, "ms")} (max{" "}
              {fixed(stats()?.transmitDelay?.maxMs, 2, "ms")})
            </td>
          </Row>
          <Row label="Longest send">
            <td>{fixed(stats()?.maxSendDurationUs, 0, "µs")}</td>
          </Row>
          <Row label="Gaps">
            <td>
              <Counter events={stats()?.gaps} />
            </td>
          </Row>
          <Row label="Rejected periods">
            <td>
              <Counter events={stats()?.rejectedPeriods} />
            </td>
          </Row>
          <Row label="Discarded packets">
            <td>
              <Counter events={stats()?.discardedPackets} />
            </td>
          </Row>
        </>
      }
      legs={
        <table class="details-table">
          <LegHeader legs={legs()} />
          <tbody>
            <LegRow
              label="Link"
              legs={legs()}
              cell={(l) => <LegUp up={leg(l)?.up} />}
            />
            <LegRow
              label="Sent packets"
              legs={legs()}
              cell={(l) => formatCount(leg(l)?.sentPackets)}
            />
            <LegRow
              label="Dropped packets"
              legs={legs()}
              cell={(l) => <Counter events={leg(l)?.droppedPackets} />}
            />
            <LegRow
              label="Failed packets"
              legs={legs()}
              cell={(l) => <Counter events={leg(l)?.failedPackets} />}
            />
          </tbody>
        </table>
      }
    />
  );
}

/** Which leg's copies arrive first, and by how much. */
function skew(value: Duration | undefined): string {
  const millis = value?.millis;
  if (millis == null) {
    return "–";
  }
  if (value?.frames === 0) {
    return "none";
  }
  const later = millis > 0 ? "secondary" : "primary";
  return `${later} ${Math.abs(millis).toFixed(2)} ms later`;
}

export function ReceiverStatus(props: { id: string }) {
  const receiver = (): Stream<ReceiverStats> | undefined =>
    monitoring.rx[props.id];
  const stats = () => receiver()?.stats;
  const legs = () => legsOf(stats()?.legs);
  const leg = (l: "primary" | "secondary") => stats()?.legs?.[l];
  return (
    <Panel
      running={receiver()?.running}
      stream={
        <>
          <StatusRow status={receiverStatus(receiver(), now())} />
          <Show when={legs().length === 1}>
            <Row label="Link">
              <td>
                <LegUp up={leg(legs()[0])?.up} />
              </td>
            </Row>
          </Show>
          <Row label="Playout">
            <td>{stats()?.muted ? "muted" : "playing"}</td>
          </Row>
          <PacketTimeRow stream={receiver()} />
          <Row label="Link offset">
            <td>
              {fixed(stats()?.requiredLinkOffset?.millis, 2, "ms")} needed,{" "}
              {fixed(receiver()?.config?.linkOffset, 2, "ms")} configured
            </td>
          </Row>
          <Row label="Packet delay">
            <td>{duration(stats()?.delay)}</td>
          </Row>
          <Row label="Network delay">
            <td>{duration(stats()?.networkDelay)}</td>
          </Row>
          <Show when={legs().length > 1}>
            <Row label="Leg skew">
              <td>{skew(stats()?.legSkew)}</td>
            </Row>
          </Show>
          <Row label="Lost packets">
            <td>
              <Counter events={stats()?.lostPackets} />
            </td>
          </Row>
          <Row label="Late packets">
            <td>
              <Counter events={stats()?.latePackets} />
            </td>
          </Row>
        </>
      }
      legs={
        <Show when={legs().length > 1}>
          <table class="details-table">
            <LegHeader legs={legs()} />
            <tbody>
              <LegRow
                label="Link"
                legs={legs()}
                cell={(l) => <LegUp up={leg(l)?.up} />}
              />
              <LegRow
                label="Lost packets"
                legs={legs()}
                cell={(l) => <Counter events={leg(l)?.lostPackets} />}
              />
              <LegRow
                label="Late packets"
                legs={legs()}
                cell={(l) => <Counter events={leg(l)?.latePackets} />}
              />
            </tbody>
          </table>
        </Show>
      }
    />
  );
}
