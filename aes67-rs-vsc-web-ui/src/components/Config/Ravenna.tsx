import { For, Show } from "solid-js";
import Select from "../Select";
import { createWbSignal } from "../../utils";

const DEFAULT_RTSP_PORT = 9090;

/**
 * The VSC as a RAVENNA node: its senders are offered via RTSP and advertised via mDNS, and sessions
 * of other RAVENNA nodes are discovered; changes apply right away.
 */
export default function Ravenna() {
  const [enabled, setEnabled] = createWbSignal<boolean, boolean>(
    "/config/ravenna/enabled",
    true,
  );
  const [nodeName, setNodeName] = createWbSignal<string, string>(
    "/config/ravenna/nodeName",
    "",
  );
  const [rtspPort, setRtspPort] = createWbSignal<number, number>(
    "/config/ravenna/rtspPort",
    DEFAULT_RTSP_PORT,
  );
  const [running] = createWbSignal<boolean, boolean>("/ravenna/running", false);
  const [vendorNodeId] = createWbSignal<string, string>(
    "/ravenna/vendorNodeId",
    "",
  );
  const [activeName] = createWbSignal<string, string>("/ravenna/nodeName", "");
  const [activePort] = createWbSignal<number | null, number>(
    "/ravenna/rtspPort",
    null,
  );
  const [error] = createWbSignal<string, string>("/ravenna/error", "");
  const [conflicts] = createWbSignal<string[], string[]>(
    "/ravenna/conflicts",
    [],
  );

  const updatePort = (value: string) => {
    if (value.trim() === "") {
      setRtspPort(DEFAULT_RTSP_PORT);
      return;
    }
    const port = Number(value);
    if (Number.isInteger(port) && port > 0 && port < 65536) {
      setRtspPort(port);
    }
  };

  return (
    <div class="config-page">
      <h2>RAVENNA</h2>

      <label class="key" for="ravenna-enabled">
        RAVENNA:
      </label>
      <Select
        id="ravenna-enabled"
        title="Take part in RAVENNA: senders are offered via RTSP and advertised via mDNS on the audio network interfaces, and sessions of RAVENNA devices show up next to the ones discovered with SAP"
        on:change={(e: Event) =>
          setEnabled((e.target as HTMLSelectElement).value === "on")
        }
        value={enabled() ? "on" : "off"}
      >
        <option value="off">Off</option>
        <option value="on">On</option>
      </Select>

      <label class="key" for="ravenna-node-name">
        Node Name:
      </label>
      <input
        id="ravenna-node-name"
        type="text"
        placeholder="NMOS label or host name"
        title="The name RAVENNA devices and controllers list the node by; it must be unique on the network"
        value={nodeName()}
        onChange={(e) => setNodeName(e.currentTarget.value.trim())}
      />

      <label class="key" for="ravenna-rtsp-port">
        RTSP Port:
      </label>
      <input
        id="ravenna-rtsp-port"
        type="number"
        min="1"
        max="65535"
        placeholder={`${DEFAULT_RTSP_PORT}`}
        title="The port senders are offered on; it is advertised via mDNS, so any free port works"
        value={rtspPort()}
        onChange={(e) => updatePort(e.currentTarget.value)}
      />

      <Show when={enabled()}>
        <span class="key">Status:</span>
        <span class="value">
          <Show
            when={running()}
            fallback={error() ? `not running: ${error()}` : "not running"}
          >
            running
          </Show>
        </span>

        <Show when={running()}>
          <span class="key">Vendor Node ID:</span>
          <span class="value">{vendorNodeId()}</span>

          <span class="key">Sessions:</span>
          <span
            class="value"
            title="Senders are offered at these RTSP URLs, by session name or by session ID"
          >
            {`rtsp://<address>:${activePort()}/by-name/<sender name>`}
          </span>
        </Show>

        <Show when={conflicts().length > 0}>
          <span class="key">Name Conflicts:</span>
          <span
            class="value"
            title="These names are already used by other devices on the network; they are advertised with a suffix until they are changed"
          >
            <For each={conflicts()}>{(name) => <div>{name}</div>}</For>
          </span>
        </Show>
      </Show>

      <Show when={running() && activeName()}>
        <span class="key">Advertised As:</span>
        <span class="value">{activeName()}</span>
      </Show>
    </div>
  );
}
