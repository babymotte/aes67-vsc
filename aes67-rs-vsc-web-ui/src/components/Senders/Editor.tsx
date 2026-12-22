import Select from "../Select";
import {
  createWbSignal,
  invalidChannels,
  invalidPacketTime,
  invalidSampleFormat,
} from "../../utils";
import { pDelete, set } from "../../worterbuch";
import { monitoring } from "../../monitoring";
import { appName } from "../../vscState";
import { createEffect, createSignal } from "solid-js";
import { IoPlay } from "solid-icons/io";
import { IoStop } from "solid-icons/io";
import { IoTrash } from "solid-icons/io";
import { createSender, deleteSender, updateSender } from "../../api";
import { showError } from "../../notifications";
import { LegEditor, legInvalid, senderLegFields } from "../Legs";

export default function Editor(props: { id: string }) {
  const [name, setName] = createWbSignal<string, string>(
    `/config/tx/${props.id}/name`,
    monitoring.configured.tx[props.id] ?? "",
  );

  const [channels, setChannels] = createWbSignal<string, number>(
    `/config/tx/${props.id}/channels`,
    "0",
    [(s) => parseInt(s, 10) || 0, (n) => n.toString()],
  );

  const [sampleFormat, setSampleFormat] = createWbSignal<string, string>(
    `/config/tx/${props.id}/sampleFormat`,
    "L24",
  );

  const [packetTime, setPacketTime] = createWbSignal<string, number>(
    `/config/tx/${props.id}/packetTime`,
    "1",
    [(s) => parseFloat(s) || 1, (n) => n.toString()],
  );

  const primary = senderLegFields(props.id, "primary");
  const secondary = senderLegFields(props.id, "secondary");

  const [channelLabels, setChannelLabels] = createWbSignal<string, string[]>(
    `/config/tx/${props.id}/channelLabels`,
    "0",
    [(s) => s.split(",").map((str) => str.trim()), (n) => n.join(", ")],
  );

  const [rtcp, setRtcp] = createWbSignal<string, boolean>(
    `/config/tx/${props.id}/rtcp`,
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
      invalidPacketTime(packetTime());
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

  const updatePacketTime = (e: Event) => {
    const input = e.target as HTMLSelectElement;
    const newPacketTime = input.value;
    setPacketTime(newPacketTime || "1");
  };

  const updateChannelLabels = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const newSource = input.value;
    setChannelLabels(newSource).then(applyLive);
  };

  const [running] = createWbSignal<boolean, boolean>(
    `/tx/${props.id}/running`,
    false,
  );

  // a running sender takes on everything but its audio format and packet time right away; those
  // fields are locked while it runs
  const applyLive = () => {
    if (running() && vscRunning() && !configInvalid()) {
      updateSender(parseInt(props.id, 10)).catch((err) =>
        showError(`Could not update sender ${props.id}`, err),
      );
    }
  };

  const start = () => {
    set(`${appName()}/config/tx/${props.id}/autostart`, true);

    createSender(parseInt(props.id, 10)).catch((err) => {
      // it would fail again when the VSC is started the next time
      set(`${appName()}/config/tx/${props.id}/autostart`, false);
      showError(`Could not start sender ${props.id}`, err);
    });
  };

  const stop = () => {
    set(`${appName()}/config/tx/${props.id}/autostart`, false);

    deleteSender(parseInt(props.id, 10)).catch((err) =>
      showError(`Could not stop sender ${props.id}`, err),
    );
  };

  const startStop = () => {
    if (running()) {
      stop();
    } else {
      start();
    }
  };

  const deleteSenderConfig = () => {
    // TODO show confirmation dialog
    // TODO invoke delete API and only remove config if successful
    pDelete(`${appName()}/config/tx/${props.id}/#`);
  };

  return (
    <div class="config-page">
      <h2>Sender Configuration</h2>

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

          <label class="key" for="ptime">
            Packet Time (ms):
          </label>
          <Select
            id="ptime"
            value={packetTime() || "1"}
            onChange={updatePacketTime}
            disabled={running()}
          >
            <option value="4">4.0</option>
            <option value="2">2.0</option>
            <option value="1">1.0</option>
            <option value="0.25">0.25</option>
            <option value="0.125">0.125</option>
          </Select>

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
            prefix="Destination"
            disabled={false}
            onChanged={applyLive}
          />
        </div>
        <div class="config-section">
          <LegEditor
            fields={secondary}
            prefix="Destination"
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
      <button id="delete" on:click={deleteSenderConfig} disabled={running()}>
        <span class="icon-label">
          <IoTrash />
          Delete
        </span>
      </button>
    </div>
  );
}
