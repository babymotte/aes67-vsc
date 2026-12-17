import Select from "../Select";
import { alsaMode, appName, running } from "../../vscState";
import { createEffect, createSignal, For, Show } from "solid-js";
import { subscribeLs } from "../../worterbuch";
import { startVsc, stopVsc } from "../../api";
import { showError } from "../../notifications";
import { IoPlay, IoStop } from "solid-icons/io";
import { createWbSignal } from "../../utils";
import { monitoring } from "../../monitoring";
import { Counter } from "../Status";

// as in the management agent
const DEFAULT_DEVICE_CHANNELS = 64;
const MAX_DEVICE_CHANNELS = 512;
// as in aes67-rs-alsa-vsc
const DEFAULT_TICK_MICROS = 1000;
const MIN_TICK_MICROS = 100;
const MAX_TICK_MICROS = 10_000;
const DEFAULT_SEND_DELAY_TICKS = 2;
const SEND_DELAY_TICKS = [1, 2, 3];

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

type PtpConfig = { nic: string | null };
// the secondary NIC's PHC is used when the primary one fails (ST 2022-7)
type PhcConfig = PtpConfig & { secondaryNic?: string | null };
type PtpMode = "system" | { phc: PhcConfig } | { internal: PtpConfig };

function secondaryNicForPtpMode(pm: PtpMode): string {
  if (typeof pm === "object" && "phc" in pm) {
    return pm.phc.secondaryNic || "";
  }
  return "";
}

function nicForPtptMode(pm: PtpMode): string | null {
  if (typeof pm === "object" && "phc" in pm) {
    return pm.phc.nic;
  } else if (typeof pm === "object" && "internal" in pm) {
    return pm.internal.nic;
  }
  return null;
}

function valueForPtptMode(pm: PtpMode): string {
  if (typeof pm === "object" && "phc" in pm) {
    return "phc";
  } else if (typeof pm === "object" && "internal" in pm) {
    return "internal";
  }
  return "system";
}

function NetworkInterfaceOption(props: { nic: string }) {
  const [enabled] = createWbSignal<boolean, boolean>(
    `/networkInterfaces/${props.nic}/active`,
    false,
  );
  const [ptpEnabled] = createWbSignal<boolean, boolean>(
    `/networkInterfaces/${props.nic}/ptp`,
    false,
  );
  return (
    <option disabled={!enabled()} value={props.nic}>
      {ptpEnabled() ? `${props.nic} ⏲️` : props.nic}
    </option>
  );
}

export default function VSC() {
  // the management agent remembers whether the VSC should run and starts it again when it can
  const startStopVSC = async (running: boolean) => {
    if (running) {
      stopVsc().catch((err) => showError("Could not stop the VSC", err));
    } else {
      startVsc().catch((err) => showError("Could not start the VSC", err));
    }
  };

  const [availableNics, setAvailableNics] = createSignal<string[]>([]);
  createEffect(() =>
    subscribeLs(`${appName()}/networkInterfaces`, (ch) => {
      console.log("available:", ch);
      setAvailableNics(ch);
    }),
  );
  const [anics, setANics] = createSignal<string[]>([]);
  const [pnics, setPNics] = createSignal<string[]>([]);
  createEffect(() => {
    const ifaces = availableNics();
    const newNics = [...ifaces];
    for (const anic of [audioNic(), secondaryAudioNic()]) {
      if (anic && !newNics.includes(anic)) {
        console.log("adding known anic", anic);
        newNics.push(anic);
      }
    }
    console.log("anics:", ifaces, "=>", newNics);
    setANics(newNics.sort((a, b) => collator.compare(a, b)));
  });
  createEffect(() => console.log("anics", anics()));
  createEffect(() => {
    const ifaces = availableNics();
    const pnic = ptpNic();
    const newNics = [...ifaces];
    if (pnic && !newNics.includes(pnic)) {
      console.log("adding known pnic", pnic);
      newNics.push(pnic);
    }
    console.log("pnics:", ifaces, "=>", newNics);
    setPNics(newNics.sort((a, b) => collator.compare(a, b)));
  });
  createEffect(() => console.log("pnics", pnics()));

  const [audioNic, setAudioNic] = createWbSignal<
    string | undefined,
    string | null
  >(`/config/audio/nic/primary`, undefined);
  // empty if there is no secondary network for redundant (ST 2022-7) streams
  const [secondaryAudioNic, setSecondaryAudioNic] = createWbSignal<
    string,
    string
  >(`/config/audio/nic/secondary`, "");
  createEffect(() => {
    console.log("audioNic", audioNic());
  });
  const [ptpMode, setPtpMode] = createWbSignal<PtpMode, PtpMode>(
    `/config/ptp`,
    "system",
  );
  const [ptpNic, setPtpNic] = createSignal<string | undefined>(undefined);
  const ptpNicSelectionDisabled = () => running() || ptpMode() === "system";
  // keeps the last interface while the system clock is selected, so it is preselected when switching back
  createEffect(() => {
    const nic = nicForPtptMode(ptpMode());
    if (nic) {
      setPtpNic(nic);
    }
  });

  const updateAudioNic = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    const nic = select.value;
    setAudioNic(nic);
  };

  const updateSecondaryAudioNic = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    setSecondaryAudioNic(select.value);
  };

  const updatePtpMode = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    const mode = select.value;

    switch (mode) {
      case "system": {
        const pm = mode;
        setPtpMode(pm);
        break;
      }
      case "phc": {
        const pm = {
          phc: {
            nic: ptpNic() || null,
            secondaryNic: secondaryNicForPtpMode(ptpMode()) || null,
          },
        };
        setPtpMode(pm);
        break;
      }
      case "internal": {
        const pm = { internal: { nic: ptpNic() || null } };
        setPtpMode(pm);
        break;
      }
    }
  };

  const updatePtpNic = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    const nic = select.value;
    const pm = ptpMode();
    if (typeof pm === "object" && "phc" in pm) {
      setPtpMode({ phc: { ...pm.phc, nic } });
    } else if (typeof pm === "object" && "internal" in pm) {
      setPtpMode({ internal: { nic } });
    }
    setPtpNic(nic);
  };

  const updatePtpSecondaryNic = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    const pm = ptpMode();
    if (typeof pm === "object" && "phc" in pm) {
      setPtpMode({ phc: { ...pm.phc, secondaryNic: select.value || null } });
    }
  };

  const [sampleRate, setSampleRate] = createWbSignal<string, number>(
    `/config/audio/sampleRate`,
    "48000",
    [(s) => parseInt(s), (v) => v.toString()],
  );
  const updateSampleRate = (e: Event) => {
    const select = e.target as HTMLSelectElement;
    setSampleRate(select.value);
  };

  // the class sent RTP packets are marked with; AES67 recommends AF41 (34)
  const [dscp, setDscp] = createWbSignal<number, number>(
    `/config/audio/dscp`,
    34,
  );
  const [dscpInput, setDscpInput] = createSignal<string | undefined>();
  const parseDscp = (s: string) => {
    const value = Number(s.trim());
    return s.trim() !== "" &&
      Number.isInteger(value) &&
      value >= 0 &&
      value < 64
      ? value
      : undefined;
  };
  const updateDscp = (e: Event) => {
    const input = e.target as HTMLInputElement;
    const value = parseDscp(input.value);
    if (value === undefined) {
      setDscpInput(input.value);
    } else {
      setDscpInput(undefined);
      setDscp(value);
    }
  };

  // the channels of the audio device the VSC exposes; streams are patched to them on the routing page
  const deviceChannels = (key: "inputs" | "outputs") => {
    const [value, setValue] = createWbSignal<number, number>(
      `/config/device/${key}`,
      DEFAULT_DEVICE_CHANNELS,
    );
    const [input, setInput] = createSignal<string | undefined>();
    const update = (e: Event) => {
      const el = e.target as HTMLInputElement;
      const parsed = Number(el.value.trim());
      if (
        el.value.trim() !== "" &&
        Number.isInteger(parsed) &&
        parsed >= 1 &&
        parsed <= MAX_DEVICE_CHANNELS
      ) {
        setInput(undefined);
        setValue(parsed);
      } else {
        setInput(el.value);
      }
    };
    return { value, input, update };
  };
  const deviceInputs = deviceChannels("inputs");
  const deviceOutputs = deviceChannels("outputs");

  // ALSA mode: how often the card moves on, and how many ticks ahead outgoing audio is stamped
  const [tickMicros, setTickMicros] = createWbSignal<number, number>(
    "/config/device/tickMicros",
    DEFAULT_TICK_MICROS,
  );
  const [tickInput, setTickInput] = createSignal<string | undefined>();
  const updateTick = (e: Event) => {
    const el = e.target as HTMLInputElement;
    const parsed = Number(el.value.trim());
    if (
      el.value.trim() !== "" &&
      Number.isInteger(parsed) &&
      parsed >= MIN_TICK_MICROS &&
      parsed <= MAX_TICK_MICROS
    ) {
      setTickInput(undefined);
      setTickMicros(parsed);
    } else {
      setTickInput(el.value);
    }
  };
  const tickFrames = () =>
    Math.max(1, Math.round((parseInt(sampleRate()) * tickMicros()) / 1e6));
  const [sendDelayTicks, setSendDelayTicks] = createWbSignal<number, number>(
    "/config/device/sendDelayTicks",
    DEFAULT_SEND_DELAY_TICKS,
  );
  const millis = (micros: number) =>
    `${(micros / 1000).toLocaleString(undefined, { maximumFractionDigits: 3 })} ms`;

  return (
    <div class="config-page">
      <h2>VSC Configuration</h2>

      <h3>General</h3>

      <label class="key" for="start-stop-vsc">
        Run:
      </label>
      <button
        class="value"
        id="start-stop-vsc"
        on:click={() => startStopVSC(running())}
      >
        {running() ? (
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

      <h3>Audio Device</h3>

      <label class="key" for="device-inputs">
        Inputs:
      </label>
      <input
        classList={{ invalid: deviceInputs.input() !== undefined }}
        disabled={running()}
        id="device-inputs"
        type="text"
        inputmode="numeric"
        title={`Channels from the network to the host, filled by receivers (1–${MAX_DEVICE_CHANNELS})`}
        value={deviceInputs.input() ?? deviceInputs.value().toString()}
        onChange={deviceInputs.update}
      />

      <label class="key" for="device-outputs">
        Outputs:
      </label>
      <input
        classList={{ invalid: deviceOutputs.input() !== undefined }}
        disabled={running()}
        id="device-outputs"
        type="text"
        inputmode="numeric"
        title={`Channels from the host to the network, taken by senders (1–${MAX_DEVICE_CHANNELS})`}
        value={deviceOutputs.input() ?? deviceOutputs.value().toString()}
        onChange={deviceOutputs.update}
      />

      <Show when={alsaMode()}>
        <label class="key" for="device-tick">
          Tick (µs):
        </label>
        <input
          classList={{ invalid: tickInput() !== undefined }}
          disabled={running()}
          id="device-tick"
          type="text"
          inputmode="numeric"
          title={`How often the card moves on, ${MIN_TICK_MICROS}–${MAX_TICK_MICROS} µs; applications' periods are multiples of it. Currently ${tickFrames()} frames at ${sampleRate()} Hz. Applies when the VSC starts.`}
          value={tickInput() ?? tickMicros().toString()}
          onChange={updateTick}
        />

        <label class="key" for="device-send-delay">
          Send Delay:
        </label>
        <Select
          disabled={running()}
          id="device-send-delay"
          title="How far ahead outgoing audio is stamped. One tick is needed to send packets on time; more absorbs ticks that come late. Applications see it as playback latency. Applies when the VSC starts."
          on:change={(e: Event) =>
            setSendDelayTicks(Number((e.target as HTMLSelectElement).value))
          }
          value={sendDelayTicks().toString()}
        >
          <For each={SEND_DELAY_TICKS}>
            {(ticks) => (
              <option value={ticks.toString()}>
                {ticks} {ticks === 1 ? "tick" : "ticks"} (
                {millis(ticks * tickMicros())})
              </option>
            )}
          </For>
        </Select>

        <Show when={running() && monitoring.device.timing}>
          {(timing) => (
            <>
              <span class="key">Late Ticks:</span>
              <span
                class="value"
                title="Ticks that started more than a tick late, and the latest start in the last second. Late ticks are harmless while they stay within the send delay minus one tick."
              >
                <Counter events={timing().lateCycles} /> · latest{" "}
                {timing().maxLateMicros ?? "–"} µs
              </span>
            </>
          )}
        </Show>
      </Show>

      <h3>Audio over IP</h3>

      <label class="key" for="sample-rate">
        Sample Rate:
      </label>
      <Select
        disabled={running()}
        id="sample-rate"
        on:change={updateSampleRate}
        value={sampleRate()}
      >
        <option value="44100">44.1 kHz</option>
        <option value="48000">48 kHz</option>
        <option value="96000">96 kHz</option>
      </Select>

      <label class="key" for="audio-nic">
        Multicast Interface:
      </label>
      <Select
        disabled={running()}
        id="audio-nic"
        on:change={updateAudioNic}
        value={audioNic()}
      >
        <For each={anics()}>
          {(nic) => <NetworkInterfaceOption nic={nic} />}
        </For>
      </Select>

      <label class="key" for="secondary-audio-nic">
        Secondary Multicast Interface (ST 2022-7):
      </label>
      <Select
        classList={{
          invalid:
            secondaryAudioNic() !== "" && secondaryAudioNic() === audioNic(),
        }}
        disabled={running()}
        id="secondary-audio-nic"
        on:change={updateSecondaryAudioNic}
        value={secondaryAudioNic()}
      >
        <option value="">None</option>
        <For each={anics().filter((nic) => nic !== audioNic())}>
          {(nic) => <NetworkInterfaceOption nic={nic} />}
        </For>
      </Select>

      <label class="key" for="dscp">
        DSCP (RTP):
      </label>
      <input
        classList={{ invalid: dscpInput() !== undefined }}
        disabled={running()}
        id="dscp"
        type="text"
        inputmode="numeric"
        title="0–63; AES67 recommends 34 (AF41) for audio and 46 (EF) for PTP"
        value={dscpInput() ?? dscp().toString()}
        onChange={updateDscp}
      />

      <h3>PTP</h3>
      <label class="key" for="ptp-mode">
        Clock Source:
      </label>
      <Select
        disabled={running()}
        id="ptp-mode"
        on:change={updatePtpMode}
        value={valueForPtptMode(ptpMode())}
      >
        <option value="system">System Clock</option>
        <option value="internal">Internal PTP Client</option>
        <option value="phc">Network Interface PHC</option>
      </Select>

      <label class="key" for="ptp-nic">
        Network Interface:
      </label>
      <Select
        disabled={ptpNicSelectionDisabled()}
        id="ptp-nic"
        on:change={updatePtpNic}
        value={ptpNic() || undefined}
      >
        <For each={pnics()}>
          {(nic) => <NetworkInterfaceOption nic={nic} />}
        </For>
      </Select>

      <label class="key" for="ptp-secondary-nic">
        Secondary Network Interface (ST 2022-7):
      </label>
      <Select
        classList={{
          invalid:
            secondaryNicForPtpMode(ptpMode()) !== "" &&
            secondaryNicForPtpMode(ptpMode()) === ptpNic(),
        }}
        disabled={running() || valueForPtptMode(ptpMode()) !== "phc"}
        id="ptp-secondary-nic"
        on:change={updatePtpSecondaryNic}
        value={secondaryNicForPtpMode(ptpMode())}
      >
        <option value="">None</option>
        <For each={pnics().filter((nic) => nic !== ptpNic())}>
          {(nic) => <NetworkInterfaceOption nic={nic} />}
        </For>
      </Select>
    </div>
  );
}
