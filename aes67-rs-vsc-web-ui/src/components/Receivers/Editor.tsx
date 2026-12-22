import Select from "../Select";
import {
  createWbSignal,
  invalidChannels,
  invalidSampleFormat,
  invalidLinkOffset,
  invalidRtpOffset,
} from "../../utils";
import { pDelete, set } from "../../worterbuch";
import { monitoring } from "../../monitoring";
import { appName } from "../../vscState";
import { createEffect, createSignal } from "solid-js";
import { IoPlay } from "solid-icons/io";
import { IoStop } from "solid-icons/io";
import { IoTrash } from "solid-icons/io";
import { createReceiver, deleteReceiver, updateReceiver } from "../../api";
import { showError } from "../../notifications";
import { LegEditor, legInvalid, receiverLegFields } from "../Legs";

export default function Editor(props: { id: string }) {
  const [name, setName] = createWbSignal<string, string>(
    `/config/rx/${props.id}/name`,
    monitoring.configured.rx[props.id] ?? "",
  );

  const [channels, setChannels] = createWbSignal<string, number>(
    `/config/rx/${props.id}/channels`,
    "0",
    [(s) => parseInt(s, 10) || 0, (n) => n.toString()],
  );

  const [sampleFormat, setSampleFormat] = createWbSignal<string, string>(
    `/config/rx/${props.id}/sampleFormat`,
    "L24",
  );

  const primary = receiverLegFields(props.id, "primary");
  const secondary = receiverLegFields(props.id, "secondary");

  const [linkOffset, setLinkOffset] = createWbSignal<string, number>(
    `/config/rx/${props.id}/linkOffset`,
    "4",
    [(s) => parseInt(s, 10) || 0, (n) => n.toString()],
  );

  const [rtpOffset, setRtpOffset] = createWbSignal<string, number>(
    `/config/rx/${props.id}/rtpOffset`,
    "0",
    [(s) => parseInt(s, 10) || 0, (n) => n.toString()],
  );

  const [channelLabels, setChannelLabels] = createWbSignal<string, string[]>(
    `/config/rx/${props.id}/channelLabels`,
    "0",
    [(s) => s.split(",").map((str) => str.trim()), (n) => n.join(", ")],
  );

  const [rtcp, setRtcp] = createWbSignal<string, boolean>(
    `/config/rx/${props.id}/rtcp`,
    "off",
    [(s) => s === "on", (b) => (b ? "on" : "off")],
  );
  const updateRtcp = (e: Event) =>
    setRtcp((e.target as HTMLSelectElement).value).then(applyLive);

  const [vscRunning] = createWbSignal<boolean, boolean>(`/running`, false);

  const [configInvalid, setConfigInvalid] = createSignal<boolean>(false);
  createEffect(() => {
    const invalid =
      invalidChannels(channels()) ||
      invalidSampleFormat(sampleFormat()) ||
      legInvalid(primary) ||
      legInvalid(secondary) ||
      invalidLinkOffset(linkOffset()) ||
      invalidRtpOffset(rtpOffset());
    setConfigInvalid(invalid);
  });

  const updateName = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newName = input.value;
    setName(newName).then(applyLive);
  };

  const updateChannels = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newChannels = input.value;
    setChannels(newChannels || "0");
  };

  const updateSampleFormat = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newSampleFormat = input.value;
    setSampleFormat(newSampleFormat || "L24");
  };

  const updateLinkOffset = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newSource = input.value;
    setLinkOffset(newSource).then(applyLive);
  };

  const updateRtpOffset = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newSource = input.value;
    setRtpOffset(newSource).then(applyLive);
  };

  const updateChannelLabels = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newSource = input.value;
    setChannelLabels(newSource).then(applyLive);
  };

  const [running] = createWbSignal<boolean, boolean>(
    `/rx/${props.id}/running`,
    false,
  );

  // a running receiver takes on everything but its audio format right away; those fields are locked
  // while it runs
  const applyLive = () => {
    if (running() && vscRunning() && !configInvalid()) {
      updateReceiver(parseInt(props.id, 10)).catch((err) =>
        showError(`Could not update receiver ${props.id}`, err),
      );
    }
  };

  const start = () => {
    set(`${appName()}/config/rx/${props.id}/autostart`, true);

    createReceiver(parseInt(props.id, 10)).catch((err) => {
      // it would fail again when the VSC is started the next time
      set(`${appName()}/config/rx/${props.id}/autostart`, false);
      showError(`Could not start receiver ${props.id}`, err);
    });
  };

  const stop = () => {
    set(`${appName()}/config/rx/${props.id}/autostart`, false);

    deleteReceiver(parseInt(props.id, 10)).catch((err) =>
      showError(`Could not stop receiver ${props.id}`, err),
    );
  };

  const startStop = () => {
    if (running()) {
      stop();
    } else {
      start();
    }
  };

  const deleteReceiverConfig = () => {
    // TODO show confirmation dialog
    pDelete(`${appName()}/config/rx/${props.id}/#`);
  };

  return (
    <div class="config-page">
      <h2>Receiver Configuration</h2>

      <div class="config-sections">
        <div class="config-section">
          <h3>General</h3>

          <label class="key" for="name">
            Name:
          </label>
          <input id="name" type="text" value={name()} onChange={updateName} />

          <label class="key" for="channels">
            Channels:
          </label>
          <input
            classList={{ invalid: invalidChannels(channels()) }}
            id="channels"
            type="text"
            inputmode="numeric"
            value={channels() || "0"}
            onChange={updateChannels}
            disabled={running()}
          />

          <label class="key" for="channelLabels">
            Channel Labels:
          </label>
          <input
            classList={{ invalid: invalidChannels(channels()) }}
            id="channelLabels"
            type="text"
            value={channelLabels() || ""}
            onChange={updateChannelLabels}
          />

          <label class="key" for="sampleFormat">
            Bit Depth:
          </label>
          <Select
            classList={{ invalid: invalidSampleFormat(sampleFormat()) }}
            id="sampleFormat"
            value={sampleFormat() || "0"}
            onChange={updateSampleFormat}
            disabled={running()}
          >
            <option value="L16">16 Bit</option>
            <option value="L24">24 Bit</option>
          </Select>

          <label class="key" for="linkOffset">
            Link Offset:
          </label>
          <input
            classList={{ invalid: invalidLinkOffset(linkOffset()) }}
            id="linkOffset"
            type="text"
            inputmode="numeric"
            value={linkOffset()}
            onChange={updateLinkOffset}
          />

          <label class="key" for="rtpOffset">
            RTP Offset:
          </label>
          <input
            classList={{ invalid: invalidRtpOffset(rtpOffset()) }}
            id="rtpOffset"
            type="text"
            inputmode="numeric"
            value={rtpOffset()}
            onChange={updateRtpOffset}
          />

          <label class="key" for="rtcp">
            RTCP:
          </label>
          <Select id="rtcp" value={rtcp()} onChange={updateRtcp}>
            <option value="off">Off</option>
            <option value="on">On</option>
          </Select>
        </div>
        <div class="config-section">
          <LegEditor
            fields={primary}
            prefix="Source"
            disabled={false}
            onChanged={applyLive}
          />
        </div>
        <div class="config-section">
          <LegEditor
            fields={secondary}
            prefix="Source"
            disabled={false}
            onChanged={applyLive}
          />
        </div>
      </div>

      <div class="separator" />
      <button
        id="startStop"
        on:click={startStop}
        disabled={configInvalid() || !vscRunning()}
      >
        {vscRunning() && running() ? (
          <span class="icon-label">
            <IoStop />
            Stop
          </span>
        ) : (
          <span class="icon-label">
            <IoPlay />
            Start
          </span>
        )}
      </button>
      <button id="delete" on:click={deleteReceiverConfig} disabled={running()}>
        <span class="icon-label">
          <IoTrash />
          Delete
        </span>
      </button>
    </div>
  );
}
