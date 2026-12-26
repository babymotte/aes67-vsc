import { createResource, For, Match, onMount, Switch } from "solid-js";
import type { Library } from "../../api";
import { closeOnBackdropClick } from "../../utils";

/** The licence texts and notices in a library's package. */
export default function LicenseDialog(props: {
  library: Library;
  loadTexts: () => Promise<string[]>;
  onClose: () => void;
}) {
  let dialog: HTMLDialogElement | undefined;
  onMount(() => dialog?.showModal());
  const [texts] = createResource(() => props.loadTexts());
  return (
    <dialog
      class="sdp-dialog license-dialog"
      ref={dialog}
      onClose={props.onClose}
      onClick={closeOnBackdropClick}
    >
      <form method="dialog">
        <h3>
          {props.library.name} {props.library.version}
        </h3>
        <Switch>
          <Match when={props.library.texts.length === 0}>
            <div>
              The library's package contains no licence text. Its declared
              licence: {props.library.license ?? "not specified"}
            </div>
          </Match>
          <Match when={texts.error}>
            <div class="dialog-error">{String(texts.error?.message)}</div>
          </Match>
          {/* .latest does not suspend, which would replace the page */}
          <Match when={texts.state !== "ready"}>
            <div class="loader">Loading...</div>
          </Match>
          <Match when={texts.latest}>
            {(it) => (
              <For each={props.library.texts}>
                {({ file, text }) => (
                  <>
                    <h4>{file}</h4>
                    <div class="sdp-text">
                      <pre>{it()[text]}</pre>
                    </div>
                  </>
                )}
              </For>
            )}
          </Match>
        </Switch>
        <div class="dialog-buttons">
          <button type="submit">Close</button>
        </div>
      </form>
    </dialog>
  );
}
