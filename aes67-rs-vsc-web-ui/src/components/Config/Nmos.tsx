import { createEffect, createSignal, For, Show } from "solid-js";
import Select from "../Select";
import { appName } from "../../vscState";
import { subscribeLs } from "../../worterbuch";
import { createWbSignal } from "../../utils";

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

type RegistryService = {
  name: string;
  url: string;
  priority: number;
  source: "configured" | "multicast" | "unicast";
};

type RegistrationStatus = {
  mode: "disabled" | "peerToPeer" | "registered";
  registry: RegistryService | null;
};

const sourceNames: Record<RegistryService["source"], string> = {
  configured: "configured",
  multicast: "mDNS",
  unicast: "unicast DNS-SD",
};

/**
 * The VSC as an NMOS node (IS-04, IS-05). It registers with a registry if it finds one (or one is
 * configured), otherwise controllers find it via mDNS (peer-to-peer); changes apply right away.
 */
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
  // empty: discover a registry via DNS-SD
  const [registryUrl, setRegistryUrl] = createWbSignal<string, string>(
    "/config/nmos/registry/url",
    "",
  );
  // empty: the system's DNS search domains
  const [registryDomain, setRegistryDomain] = createWbSignal<string, string>(
    "/config/nmos/registry/domain",
    "",
  );
  const [registration] = createWbSignal<
    RegistrationStatus | null,
    RegistrationStatus
  >("/nmos/registration", null);
  const [registries] = createWbSignal<RegistryService[], RegistryService[]>(
    "/nmos/registries",
    [],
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
  const selected = () => (interfaces().length > 0 ? interfaces() : audioNics());
  // selected ones that are gone (e.g. an unplugged adapter) are shown too, so they can be removed
  const shownNics = () =>
    [...new Set([...availableNics(), ...selected()])].sort((a, b) =>
      collator.compare(a, b),
    );
  const missing = (nic: string) => !availableNics().includes(nic);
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
        title="Publish the VSC as an NMOS node: it registers with an NMOS registry, or, while there is none, controllers find it via mDNS (peer-to-peer); they connect its senders and receivers through IS-05"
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
        <For each={shownNics()}>
          {(nic) => (
            <label
              style={{ "margin-right": "1em", "white-space": "nowrap" }}
              title={
                missing(nic)
                  ? "This network interface does not exist (anymore); the node ignores it"
                  : undefined
              }
            >
              <input
                type="checkbox"
                checked={selected().includes(nic)}
                onChange={(e) => toggleInterface(nic, e.currentTarget.checked)}
              />{" "}
              {missing(nic) ? `${nic} (missing)` : nic}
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

      <h3>Registry</h3>

      <label class="key" for="nmos-registry-url">
        Registry URL:
      </label>
      <input
        id="nmos-registry-url"
        type="text"
        placeholder="discover via DNS-SD"
        title="The Registration API to register with, e.g. http://registry:80; empty to discover registries via unicast DNS-SD and mDNS (_nmos-register._tcp)"
        value={registryUrl()}
        onChange={(e) => setRegistryUrl(e.currentTarget.value.trim())}
      />

      <label class="key" for="nmos-registry-domain">
        DNS-SD Domain:
      </label>
      <input
        id="nmos-registry-domain"
        type="text"
        placeholder="system search domains"
        title="The DNS domain registries are looked up in via unicast DNS-SD; empty for the system's search domains. Registries advertised via mDNS are found as well"
        disabled={registryUrl() !== ""}
        value={registryDomain()}
        onChange={(e) => setRegistryDomain(e.currentTarget.value.trim())}
      />

      <Show when={enabled()}>
        <span class="key">Status:</span>
        <span class="value">
          {(() => {
            const status = registration();
            if (status?.mode === "registered" && status.registry) {
              return `registered with ${status.registry.name} (${status.registry.url})`;
            }
            if (status?.mode === "peerToPeer") {
              return registries().length > 0
                ? "peer-to-peer: no registry can be used right now"
                : "peer-to-peer: no registry found";
            }
            return "starting";
          })()}
        </span>

        <span class="key">Registries:</span>
        <span class="value">
          <Show when={registries().length > 0} fallback="none found">
            <For
              each={[...registries()].sort((a, b) => a.priority - b.priority)}
            >
              {(registry) => (
                <div>
                  {registry.name} ({registry.url}, priority {registry.priority},{" "}
                  {sourceNames[registry.source]})
                </div>
              )}
            </For>
          </Show>
        </span>
      </Show>
    </div>
  );
}
