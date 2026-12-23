/*
 * The status panels below the sender and receiver editors, see docs/design/web-ui.md.
 */
import { createSignal, For, Show, type JSX } from "solid-js";
import { IoCheckmark, IoCopyOutline } from "solid-icons/io";
import {
  LEGS,
  monitoring,
  now,
  type Duration,
  type Leg,
  type ReceiverStats,
  type RtcpReceiver,
  type RtcpSender,
  type SenderStats,
  type Stream,
} from "../monitoring";
import { legsOf, receiverStatus, senderStatus } from "../status";
import { createWbSignal } from "../utils";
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

/** The stream as a whole, its legs and anything else: a column in portrait, a row in landscape. */
function Panel(props: {
  running: boolean | undefined;
  stream: JSX.Element;
  legs: JSX.Element;
  extra?: JSX.Element;
}) {
  return (
    <div class="card stream-status">
      <Show when={props.running} fallback="Not running.">
        <table class="details-table">
          <tbody>{props.stream}</tbody>
        </table>
        {props.legs}
        {props.extra}
      </Show>
    </div>
  );
}

/** The receivers that report on a sender's stream via RTCP, on all legs. */
function RtcpReceivers(props: { sender: Stream<SenderStats> | undefined }) {
  const receivers = () =>
    LEGS.flatMap((leg) =>
      Object.values(props.sender?.rtcp?.[leg] ?? {}).map(
        (receiver): [Leg, RtcpReceiver] => [leg, receiver],
      ),
    );
  const redundant = () => props.sender?.stats?.legs?.secondary != null;
  return (
    <table class="details-table">
      <thead>
        <tr>
          <th>RTCP receivers</th>
          <Show when={redundant()}>
            <th>Leg</th>
          </Show>
          <th>Loss</th>
          <th>Jitter</th>
          <th>Round trip</th>
        </tr>
      </thead>
      <tbody>
        <For
          each={receivers()}
          fallback={
            <tr>
              <td class="empty">none</td>
            </tr>
          }
        >
          {([leg, receiver]) => (
            <tr>
              <td title={receiver.address}>
                {receiver.cname ?? receiver.address ?? "–"}
              </td>
              <Show when={redundant()}>
                <td>{leg}</td>
              </Show>
              <td
                title={`${formatCount(receiver.cumulativeLost)} packets lost in total`}
              >
                {fixed(
                  receiver.fractionLost == null
                    ? null
                    : receiver.fractionLost * 100,
                  1,
                  "%",
                )}
              </td>
              <td>{fixed(receiver.jitterMs, 2, "ms")}</td>
              <td>{fixed(receiver.roundTripMs, 2, "ms")}</td>
            </tr>
          )}
        </For>
      </tbody>
    </table>
  );
}

/** A stream's sender as its RTCP packets describe it. */
function rtcpSender(sender: RtcpSender | undefined): string {
  if (sender == null) {
    return "–";
  }
  const name = sender.cname ?? "unknown";
  return sender.ended ? `${name} (ended the stream)` : name;
}

export function SenderStatus(props: { id: string }) {
  const sender = (): Stream<SenderStats> | undefined => monitoring.tx[props.id];
  // where RAVENNA receivers get the session description, while the sender runs and RAVENNA is on
  const [rtspUrls] = createWbSignal<string[], string[]>(
    `/ravenna/sessions/${props.id}/urls`,
    [],
  );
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
          <Show when={sender()?.running && rtspUrls().length > 0}>
            <Row label="RTSP">
              <td title="The RAVENNA (RTSP) URL of the session, for receivers that cannot discover it themselves">
                <For each={rtspUrls()}>{(url) => <RtspLink url={url} />}</For>
              </td>
            </Row>
          </Show>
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
      extra={
        <Show when={sender()?.config?.rtcp}>
          <RtcpReceivers sender={sender()} />
        </Show>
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
            <Show when={receiver()?.config?.rtcp}>
              <Row label="Sender">
                <td>{rtcpSender(leg(legs()[0])?.sender)}</td>
              </Row>
            </Show>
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
              <Show when={receiver()?.config?.rtcp}>
                <LegRow
                  label="Sender"
                  legs={legs()}
                  cell={(l) => rtcpSender(leg(l)?.sender)}
                />
              </Show>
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

/** An RTSP URL as a link, with a button that copies it. */
function RtspLink(props: { url: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    if (await copyToClipboard(props.url)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }
  };
  return (
    <div class="rtsp-link">
      <a href={props.url}>{props.url}</a>
      <button
        class="icon-button"
        title={copied() ? "Copied" : "Copy to clipboard"}
        on:click={copy}
      >
        <Show when={copied()} fallback={<IoCopyOutline />}>
          <IoCheckmark />
        </Show>
      </button>
    </div>
  );
}

/** The clipboard API only exists in secure contexts (https, localhost): fall back to a selected text field. */
async function copyToClipboard(text: string): Promise<boolean> {
  if (navigator.clipboard) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // fall through
    }
  }
  const field = document.createElement("textarea");
  field.value = text;
  field.style.position = "fixed";
  field.style.opacity = "0";
  document.body.appendChild(field);
  field.select();
  try {
    return document.execCommand("copy");
  } finally {
    field.remove();
  }
}
