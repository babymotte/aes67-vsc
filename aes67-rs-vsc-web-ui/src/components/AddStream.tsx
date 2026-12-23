/*
 * The buttons in the header that create senders and receivers. A new stream is selected by navigating
 * to it.
 */
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Match,
  onCleanup,
  onMount,
  Show,
  Switch,
} from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  createReceiverConfig,
  createSenderConfig,
  type ReceiverSource,
} from "../api";
import { showError } from "../notifications";
import { appName } from "../vscState";
import { pSubscribe } from "../worterbuch";

export function AddSenderButton() {
  const navigate = useNavigate();
  const add = () =>
    createSenderConfig()
      .then((id) => navigate(`/tx/${id}`))
      .catch((error) => showError("Could not add a sender", error));
  return (
    <button title="Add sender" onClick={add}>
      +
    </button>
  );
}

const collator = new Intl.Collator(undefined, {
  numeric: true,
  sensitivity: "base",
});

/** `sources`: how the session was discovered, e.g. `SAP` or `RAVENNA`. */
type Session = { id: string; name: string; sources: string[] };

/** The sessions found by discovery, by name. */
function discoveredSessions() {
  const [names, setNames] = createSignal<Map<string, string>>(new Map());
  const [sources, setSources] = createSignal<Map<string, string[]>>(new Map());
  // keys are `<app>/discovery/sessions/<id>/<name|sources>`
  const byId = <T,>(entries: Map<string, T>) =>
    new Map(Array.from(entries, ([key, value]) => [key.split("/")[3], value]));
  createEffect(() => {
    pSubscribe<string>(`${appName()}/discovery/sessions/?/name`, (it) =>
      setNames(byId(it)),
    );
    pSubscribe<string[]>(`${appName()}/discovery/sessions/?/sources`, (it) =>
      setSources(byId(it)),
    );
  });
  return createMemo<Session[]>(() =>
    Array.from(names(), ([id, name]) => ({
      id,
      name,
      sources: sources().get(id) ?? [],
    })).sort((a, b) => collator.compare(a.name, b.name)),
  );
}

export function AddReceiverButton() {
  const navigate = useNavigate();
  const [open, setOpen] = createSignal(false);
  const [filter, setFilter] = createSignal("");
  const sessions = discoveredSessions();
  const shown = createMemo(() => {
    const f = filter().trim().toLowerCase();
    return f
      ? sessions().filter((it) => it.name.toLowerCase().includes(f))
      : sessions();
  });

  const [sdpDialogOpen, setSdpDialogOpen] = createSignal(false);

  let root: HTMLDivElement | undefined;

  // close on a click outside the menu or on Escape
  createEffect(() => {
    if (!open()) {
      return;
    }
    const onClick = (e: MouseEvent) => {
      if (root && !root.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setOpen(false);
      }
    };
    document.addEventListener("mousedown", onClick);
    document.addEventListener("keydown", onKey);
    onCleanup(() => {
      document.removeEventListener("mousedown", onClick);
      document.removeEventListener("keydown", onKey);
    });
  });

  const add = (source?: ReceiverSource) => {
    setOpen(false);
    setFilter("");
    createReceiverConfig(source)
      .then((id) => navigate(`/rx/${id}`))
      .catch((error) => showError("Could not add a receiver", error));
  };

  return (
    <div class="dropdown" ref={root}>
      <button
        title="Add receiver"
        classList={{ active: open() }}
        onClick={() => setOpen(!open())}
      >
        +
      </button>
      <Show when={open()}>
        <div class="dropdown-menu">
          <div class="menuitem" onClick={() => add()}>
            Blank receiver
          </div>
          <div
            class="menuitem"
            onClick={() => {
              setOpen(false);
              setSdpDialogOpen(true);
            }}
          >
            From SDP …
          </div>
          <div class="menu-section">Discovered sessions</div>
          <Show
            when={sessions().length > 0}
            fallback={<div class="menu-note">No sessions discovered</div>}
          >
            <Show when={sessions().length > 8}>
              <input
                class="menu-filter"
                type="search"
                placeholder="Filter …"
                value={filter()}
                onInput={(e) => setFilter(e.currentTarget.value)}
              />
            </Show>
            <div class="menu-scroll">
              <For
                each={shown()}
                fallback={<div class="menu-note">No matching sessions</div>}
              >
                {(session) => (
                  <div
                    class="menuitem"
                    title={
                      session.sources.length > 0
                        ? `${session.name} (discovered via ${session.sources.join(" and ")})`
                        : session.name
                    }
                    onClick={() => add({ sessionId: session.id })}
                  >
                    {session.name}
                    <Show when={session.sources.length > 0}>
                      <span class="menu-source">
                        {session.sources.join(" + ")}
                      </span>
                    </Show>
                  </div>
                )}
              </For>
            </div>
          </Show>
        </div>
      </Show>
      <Show when={sdpDialogOpen()}>
        <SdpDialog
          onCreated={(id) => {
            setSdpDialogOpen(false);
            navigate(`/rx/${id}`);
          }}
          onCancel={() => setSdpDialogOpen(false)}
        />
      </Show>
    </div>
  );
}

type SdpInput = "content" | "url";

/** Asks for an SDP, pasted or as a URL to fetch it from, and creates a receiver from it. */
function SdpDialog(props: {
  onCreated: (id: string) => void;
  onCancel: () => void;
}) {
  const [input, setInput] = createSignal<SdpInput>("url");
  const [content, setContent] = createSignal("");
  const [url, setUrl] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string>();

  const value = () => (input() === "content" ? content() : url()).trim();

  let dialog: HTMLDialogElement | undefined;
  onMount(() => dialog?.showModal());

  const create = (e: SubmitEvent) => {
    e.preventDefault();
    if (!value() || busy()) {
      return;
    }
    setBusy(true);
    setError();
    createReceiverConfig(
      input() === "content" ? { content: value() } : { url: value() },
    )
      .then(props.onCreated)
      .catch((err: Error) => setError(err.message))
      .finally(() => setBusy(false));
  };

  return (
    // Escape closes the dialog
    <dialog class="sdp-dialog" ref={dialog} onClose={props.onCancel}>
      <form onSubmit={create}>
        <h3>Create receiver from SDP</h3>
        <div class="segmented">
          <button
            type="button"
            classList={{ selected: input() === "url" }}
            onClick={() => setInput("url")}
          >
            URL
          </button>
          <button
            type="button"
            classList={{ selected: input() === "content" }}
            onClick={() => setInput("content")}
          >
            SDP content
          </button>
        </div>
        <Switch>
          <Match when={input() === "content"}>
            <textarea
              rows={14}
              spellcheck={false}
              placeholder={"v=0\no=- 1 0 IN IP4 192.168.1.1\ns=…"}
              value={content()}
              onInput={(e) => setContent(e.currentTarget.value)}
              autofocus
            />
          </Match>
          <Match when={input() === "url"}>
            <input
              type="url"
              placeholder="http://192.168.1.1/stream.sdp"
              title="An HTTP URL of an SDP file, or the RTSP URL of a RAVENNA session, e.g. rtsp://192.168.1.1/by-name/Stage%20left"
              value={url()}
              onInput={(e) => setUrl(e.currentTarget.value)}
              autofocus
            />
          </Match>
        </Switch>
        <Show when={error()}>
          {(message) => <div class="dialog-error">{message()}</div>}
        </Show>
        <div class="dialog-buttons">
          <button type="button" onClick={() => dialog?.close()}>
            Cancel
          </button>
          <button type="submit" disabled={!value() || busy()}>
            {busy() ? "Creating …" : "Create"}
          </button>
        </div>
      </form>
    </dialog>
  );
}
