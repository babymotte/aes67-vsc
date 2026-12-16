/*
 * The channel groups of the audio device: named runs of device channels that the ALSA card offers to
 * applications as devices of their own (`aplay -L`), e.g. `aes67_out_1_2`.
 */
import { createEffect, createSignal, For, Show } from "solid-js";
import { createStore, reconcile, unwrap } from "solid-js/store";
import {
  setChannelGroups,
  type ChannelGroup,
  type ChannelGroups,
} from "../../api";
import { monitoring } from "../../monitoring";
import { showError } from "../../notifications";
import { running } from "../../vscState";

type Direction = "outputs" | "inputs";

const directions: { key: Direction; title: string; alias: string }[] = [
  { key: "outputs", title: "Outputs (to the network)", alias: "out" },
  { key: "inputs", title: "Inputs (from the network)", alias: "in" },
];

/** The card's ALSA id from the device name, e.g. "AES67_1" from "hw:3 (AES67_1)". */
function cardId(): string | undefined {
  return monitoring.device.info?.name?.match(/\(([^)]+)\)$/)?.[1];
}

function aliasName(group: ChannelGroup, direction: string): string {
  const prefix = (cardId() ?? "aes67").toLowerCase().replace(/[^a-z0-9]/g, "_");
  const first = group.first + 1;
  const last = group.first + group.channels;
  return last <= first
    ? `${prefix}_${direction}_${first}`
    : `${prefix}_${direction}_${first}_${last}`;
}

function NumberInput(props: {
  value: number;
  min: number;
  onChange: (value: number) => void;
}) {
  return (
    <input
      type="number"
      min={props.min}
      value={props.value}
      style={{ width: "5em" }}
      onChange={(e) => {
        const value = Number(e.currentTarget.value);
        if (Number.isInteger(value) && value >= props.min) {
          props.onChange(value);
        } else {
          e.currentTarget.value = String(props.value);
        }
      }}
    />
  );
}

export default function Groups() {
  const [draft, setDraft] = createStore<ChannelGroups>({
    inputs: [],
    outputs: [],
  });
  const [dirty, setDirty] = createSignal(false);
  const published = () => monitoring.device.groups;

  // follow the published groups until the user changes something
  createEffect(() => {
    const groups = published();
    if (groups && !dirty()) {
      setDraft(reconcile(structuredClone(unwrap(groups))));
    }
  });

  const channels = (direction: Direction) =>
    monitoring.device.info?.[direction] ?? 0;

  const change = (fn: () => void) => {
    fn();
    setDirty(true);
  };

  const add = (direction: Direction) =>
    change(() => {
      const end = Math.max(
        0,
        ...draft[direction].map((g) => g.first + g.channels),
      );
      setDraft(direction, draft[direction].length, {
        name: `${direction === "outputs" ? "Out" : "In"} ${end + 1}+${end + 2}`,
        first: end,
        channels: 2,
      });
    });

  const save = async (groups: ChannelGroups | null) => {
    try {
      await setChannelGroups(groups);
      setDirty(false);
    } catch (e) {
      showError("Could not save the channel groups", e);
    }
  };

  return (
    <div class="config-page">
      <h2>Channel groups</h2>
      <Show
        when={running() && published()}
        fallback={
          <p style={{ "grid-column": "span 2" }}>
            The channel groups can be edited while the virtual sound card runs.
          </p>
        }
      >
        <p style={{ "grid-column": "span 2" }}>
          In ALSA mode, every group is a device of its own that applications can
          open (listed by <code>aplay -L</code>). Several applications can use
          the card at once, as long as they use different groups. Groups must
          not overlap.
        </p>
        <For each={directions}>
          {(direction) => (
            <>
              <h3>{direction.title}</h3>
              <table class="groups-table">
                <thead>
                  <tr>
                    <th>Name</th>
                    <th>First channel</th>
                    <th>Channels</th>
                    <th>ALSA device</th>
                    <th />
                  </tr>
                </thead>
                <tbody>
                  <For each={draft[direction.key]}>
                    {(group, i) => (
                      <tr>
                        <td>
                          <input
                            type="text"
                            value={group.name}
                            maxLength={64}
                            onChange={(e) =>
                              change(() =>
                                setDraft(
                                  direction.key,
                                  i(),
                                  "name",
                                  e.currentTarget.value,
                                ),
                              )
                            }
                          />
                        </td>
                        <td>
                          <NumberInput
                            value={group.first + 1}
                            min={1}
                            onChange={(v) =>
                              change(() =>
                                setDraft(direction.key, i(), "first", v - 1),
                              )
                            }
                          />
                        </td>
                        <td>
                          <NumberInput
                            value={group.channels}
                            min={1}
                            onChange={(v) =>
                              change(() =>
                                setDraft(direction.key, i(), "channels", v),
                              )
                            }
                          />
                        </td>
                        <td>
                          <code>{aliasName(group, direction.alias)}</code>
                        </td>
                        <td>
                          <button
                            title="Remove the group"
                            onClick={() =>
                              change(() =>
                                setDraft(direction.key, (groups) =>
                                  groups.filter((_, j) => j !== i()),
                                ),
                              )
                            }
                          >
                            ✕
                          </button>
                        </td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
              <div style={{ "grid-column": "span 2" }}>
                <button
                  disabled={
                    draft[direction.key].reduce(
                      (end, g) => Math.max(end, g.first + g.channels),
                      0,
                    ) >= channels(direction.key)
                  }
                  onClick={() => add(direction.key)}
                >
                  Add group
                </button>
              </div>
            </>
          )}
        </For>
        <div class="separator" />
        <div style={{ "grid-column": "span 2", display: "flex", gap: "1em" }}>
          <button
            disabled={!dirty()}
            onClick={() => save(structuredClone(unwrap(draft)))}
          >
            Save
          </button>
          <button
            disabled={!dirty()}
            onClick={() => {
              setDirty(false);
              const groups = published();
              if (groups) {
                setDraft(reconcile(structuredClone(unwrap(groups))));
              }
            }}
          >
            Discard changes
          </button>
          <button
            title="Stereo pairs of all channels"
            onClick={() => save(null)}
          >
            Reset to stereo pairs
          </button>
        </div>
      </Show>
    </div>
  );
}
