/*
 * The sender and receiver pages: a list of the configured streams on the left, the selected one on
 * the right. The selection is part of the URL (`/tx/<id>`, `/rx/<id>`), so selecting a stream, e.g.
 * one that has just been created, is navigating to it.
 */
import { createMemo, For, Show, type JSX } from "solid-js";
import { useNavigate } from "@solidjs/router";
import { monitoring, now } from "../monitoring";
import { receiverStatus, senderStatus } from "../status";
import { StatusDot } from "./Status";

export type StreamKind = "tx" | "rx";

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

type Entry = { id: string; label: string };

/** Streams by label, unnamed ones by ID. */
function sorted(names: Record<string, string>): Entry[] {
  return Object.entries(names)
    .map(([id, name]) => ({ id, label: name?.trim() ? name : id }))
    .sort(
      (a, b) => collator.compare(a.label, b.label) || a.id.localeCompare(b.id),
    );
}

function level(kind: StreamKind, id: string) {
  const t = now();
  return kind === "tx"
    ? senderStatus(monitoring.tx[id], t).level
    : receiverStatus(monitoring.rx[id], t).level;
}

/**
 * `select`: the ID from the URL. While it does not name a configured stream (yet), the first one is
 * shown.
 */
export default function StreamList(props: {
  kind: StreamKind;
  select?: string;
  children: (id: string) => JSX.Element;
}) {
  const navigate = useNavigate();
  const streams = createMemo(() => sorted(monitoring.configured[props.kind]));
  const selected = createMemo(() => {
    const all = streams();
    return all.find((it) => it.id === props.select)?.id ?? all[0]?.id;
  });

  return (
    <div class="tab-content">
      <div class="sub-menu">
        <ul>
          <For each={streams()}>
            {(stream) => (
              <li
                classList={{ selected: selected() === stream.id }}
                onClick={() => navigate(`/${props.kind}/${stream.id}`)}
              >
                <span class="icon-label" style={{ "justify-content": "start" }}>
                  <StatusDot level={level(props.kind, stream.id)} />
                  {stream.label}
                </span>
              </li>
            )}
          </For>
        </ul>
      </div>
      <div class="main-view">
        <Show when={selected()} keyed>
          {(id) => <div class="stream-page">{props.children(id)}</div>}
        </Show>
      </div>
    </div>
  );
}
