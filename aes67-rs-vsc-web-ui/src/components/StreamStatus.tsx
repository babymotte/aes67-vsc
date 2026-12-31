/*
 * The status panels below the sender and receiver editors, see docs/design/web-ui.md.
 */
import { createSignal, For, onMount, Show, type JSX } from "solid-js";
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
import { closeOnBackdropClick, createWbSignal } from "../utils";
import { appName } from "../vscState";
import {
  fixed,
  LegHeader,
  LegRow,
  LegUp,
  Row,
  StatusRow,
} from "./DetailsTable";
import DelayChart from "./DelayChart";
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
  // the session as discovery sees it, i.e. as it is announced
  const [sdp] = createWbSignal<string, string>(
    `/discovery/sessions/${props.id}`,
    "",
  );
  const [showSdp, setShowSdp] = createSignal(false);
  const stats = () => sender()?.stats;
  const legs = () => legsOf(stats()?.legs);
  const leg = (l: "primary" | "secondary") => stats()?.legs?.[l];
  return (
    <Panel
      running={sender()?.running}
      stream={
        <>
          <StatusRow status={senderStatus(sender(), now())} />
          <Show when={sender()?.addressConflicts?.length}>
            <Row label="Address conflicts">
              <td
                class="level-warn"
                title="Receivers that do not filter by source address will mix both streams. Change the destination address of one of the senders."
              >
                <For each={sender()?.addressConflicts}>
                  {(conflict) => (
                    <div>
                      {conflict.address} is also used by "{conflict.name}" from{" "}
                      {conflict.origin}
                    </div>
                  )}
                </For>
              </td>
            </Row>
          </Show>
          <PacketTimeRow stream={sender()} />
          <Show when={sdp()}>
            <Row label="Session">
              <td>
                <button
                  title="Show the session description (SDP) this sender announces, and where to get it"
                  onClick={() => setShowSdp(true)}
                >
                  SDP
                </button>
                <Show when={showSdp()}>
                  <SdpDialog
                    id={props.id}
                    sdp={sdp()}
                    rtspUrls={rtspUrls()}
                    onClose={() => setShowSdp(false)}
                  />
                </Show>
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
      extra={
        <Show when={receiver()?.delayHistogram}>
          {(histogram) => (
            <DelayChart
              id={props.id}
              histogram={histogram()}
              linkOffset={receiver()?.config?.linkOffset}
              needed={stats()?.requiredLinkOffset?.millis}
            />
          )}
        </Show>
      }
    />
  );
}

/** An RTSP URL as a link, with a button that copies it. */
function RtspLink(props: { url: string }) {
  return (
    <div class="copy-link">
      <a href={props.url}>{props.url}</a>
      <CopyButton text={props.url} />
    </div>
  );
}

/** A session's SDP, and where to get it: worterbuch's HTTP API, and RTSP while RAVENNA is on. */
function SdpDialog(props: {
  id: string;
  sdp: string;
  rtspUrls: string[];
  onClose: () => void;
}) {
  let dialog: HTMLDialogElement | undefined;
  onMount(() => dialog?.showModal());
  // the web UI is served on every interface: one link per leg, by the address the leg is sent from
  const urls = () => {
    const location = window.location;
    const port = location.port ? `:${location.port}` : "";
    const path = `/api/v1/get/${appName()}/discovery/sessions/${props.id}?raw`;
    return sourceAddresses(props.sdp).map((address) => {
      const host = address.includes(":") ? `[${address}]` : address;
      return `${location.protocol}//${host}${port}${path}`;
    });
  };
  return (
    // Escape and a click outside close the dialog
    <dialog
      class="sdp-dialog"
      ref={dialog}
      onClose={props.onClose}
      onClick={closeOnBackdropClick}
    >
      <form method="dialog">
        <h3>Session description</h3>
        <div class="sdp-text">
          <pre>{props.sdp}</pre>
          <CopyButton text={props.sdp} />
        </div>
        <Show when={urls().length > 0}>
          <h4>HTTP</h4>
          <For each={urls()}>
            {(url) => (
              <div class="copy-link">
                <a href={url} target="_blank" rel="noopener">
                  {url}
                </a>
                <CopyButton text={url} />
              </div>
            )}
          </For>
        </Show>
        <Show when={props.rtspUrls.length > 0}>
          <h4 title="For RAVENNA receivers that cannot discover the session themselves, and for players like VLC">
            RTSP
          </h4>
          <For each={props.rtspUrls}>{(url) => <RtspLink url={url} />}</For>
        </Show>
        <div class="dialog-buttons">
          <button type="submit">Close</button>
        </div>
      </form>
    </dialog>
  );
}

/**
 * The address each leg (media section) of an SDP is sent from, in order: its source filter, or the
 * origin's address.
 */
function sourceAddresses(sdp: string): string[] {
  const lines = sdp.split(/\r?\n/);
  const origin = lines
    .find((line) => line.startsWith("o="))
    ?.trim()
    .split(/\s+/)[5];
  const addresses: string[] = [];
  let leg: string | undefined | null = null;
  for (const line of lines) {
    if (line.startsWith("m=")) {
      if (leg !== null) {
        addresses.push(leg ?? origin ?? "");
      }
      leg = undefined;
    } else if (leg !== null && line.startsWith("a=source-filter:")) {
      // a=source-filter: incl IN IP4 <destination> <source>
      leg = line.trim().split(/\s+/).at(-1);
    }
  }
  if (leg !== null) {
    addresses.push(leg ?? origin ?? "");
  }
  return [...new Set(addresses.filter((address) => address))];
}

/** Copies a text, and confirms it for a moment. */
function CopyButton(props: { text: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    if (await copyToClipboard(props.text)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }
  };
  return (
    <button
      type="button"
      class="icon-button copy-button"
      title={copied() ? "Copied" : "Copy to clipboard"}
      on:click={copy}
    >
      <Show when={copied()} fallback={<IoCopyOutline />}>
        <IoCheckmark />
      </Show>
    </button>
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
