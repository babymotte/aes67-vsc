import { createEffect, createSignal, For, Show } from "solid-js";
import Select from "../Select";
import { appName } from "../../vscState";
import { subscribeLs } from "../../worterbuch";
import { createWbSignal } from "../../utils";

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

/** The VSC as an NMOS node (IS-04, IS-05), found by controllers via mDNS; changes apply right away. */
export default function Nmos() {
  const [enabled, setEnabled] = createWbSignal<boolean, boolean>(
    "/config/nmos/enabled",
    false,
  );
  const [label, setLabel] = createWbSignal<string, string>(
    "/config/nmos/label",
    "",
  );
  // empty: the audio network interfaces
  const [interfaces, setInterfaces] = createWbSignal<string[], string[]>(
    "/config/nmos/interfaces",
    [],
  );
  const [audioNic] = createWbSignal<string, string>(
    "/config/audio/nic/primary",
    "",
  );
  const [secondaryAudioNic] = createWbSignal<string, string>(
    "/config/audio/nic/secondary",
    "",
  );
  const [nodeId] = createWbSignal<string, string>("/nmos/nodeId", "");
  const [url] = createWbSignal<string, string>("/nmos/url", "");

  const [availableNics, setAvailableNics] = createSignal<string[]>([]);
  createEffect(() =>
    subscribeLs(`${appName()}/networkInterfaces`, (nics) =>
      setAvailableNics([...nics].sort((a, b) => collator.compare(a, b))),
    ),
  );
  const audioNics = () =>
    [audioNic(), secondaryAudioNic()].filter((nic) => nic !== "");
  const selected = () =>
    interfaces().length > 0 ? interfaces() : audioNics();
  const toggleInterface = (nic: string, on: boolean) => {
    const next = selected().filter((it) => it !== nic);
    if (on) {
      next.push(nic);
    }
    setInterfaces(next.sort((a, b) => collator.compare(a, b)));
  };

  return (
    <div class="config-page">
      <h2>NMOS</h2>

      <h3>Node</h3>

      <label class="key" for="nmos-enabled">
        NMOS:
      </label>
      <Select
        id="nmos-enabled"
        title="Publish the VSC as an NMOS node: controllers find it via mDNS (peer-to-peer, no registry) and connect its senders and receivers through IS-05"
        on:change={(e: Event) =>
          setEnabled((e.target as HTMLSelectElement).value === "on")
        }
        value={enabled() ? "on" : "off"}
      >
        <option value="off">Off</option>
        <option value="on">On</option>
      </Select>

      <label class="key" for="nmos-label">
        Label:
      </label>
      <input
        id="nmos-label"
        type="text"
        placeholder="host name"
        title="How controllers list the node"
        value={label()}
        onChange={(e) => setLabel(e.currentTarget.value.trim())}
      />

      <span class="key">Advertised On:</span>
      <span
        class="value"
        title="The network interfaces the node is advertised on and its APIs are announced for; by default the audio interfaces"
      >
        <For each={availableNics()}>
          {(nic) => (
            <label style={{ "margin-right": "1em", "white-space": "nowrap" }}>
              <input
                type="checkbox"
                checked={selected().includes(nic)}
                onChange={(e) => toggleInterface(nic, e.currentTarget.checked)}
              />{" "}
              {nic}
            </label>
          )}
        </For>
      </span>

      <Show when={nodeId()}>
        <span class="key">Node ID:</span>
        <span class="value">{nodeId()}</span>
      </Show>

      <Show when={enabled()}>
        <span class="key">Node API:</span>
        <span class="value">
          <Show
            when={url()}
            fallback="none of the interfaces it is advertised on has an address"
          >
            <a
              href={`${url()}/x-nmos/node/v1.3/`}
              target="_blank"
              rel="noreferrer"
            >
              {`${url()}/x-nmos/node/v1.3/`}
            </a>
          </Show>
        </span>
      </Show>
    </div>
  );
}
