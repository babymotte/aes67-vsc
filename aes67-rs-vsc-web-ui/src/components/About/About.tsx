import {
  createResource,
  createSignal,
  For,
  Match,
  Show,
  Switch,
} from "solid-js";
import { fetchAbout, fetchLicenseTexts, type Library } from "../../api";
import { connected } from "../../worterbuch";
import { Row } from "../DetailsTable";
import LicenseDialog from "./LicenseDialog";

/** Generated from package-lock.json when the web UI is built, see vite.config.ts. */
declare const __WEB_UI_LIBRARIES__: { libraries: Library[]; texts: string[] };

// the constant is replaced by its value wherever it is used, so only here
const WEB_UI = __WEB_UI_LIBRARIES__;

const SOURCE_URL = "https://github.com/babymotte/aes67-vsc";
const LICENSE_URL = "https://www.gnu.org/licenses/agpl-3.0.html";

function Link(props: { href: string; label: string }) {
  return (
    <a href={props.href} target="_blank" rel="noreferrer">
      {props.label}
    </a>
  );
}

function Libraries(props: {
  title: string;
  libraries: Library[];
  /** Called when a licence is opened. */
  loadTexts: () => Promise<string[]>;
}) {
  const [selected, setSelected] = createSignal<Library | null>(null);
  return (
    <details class="card">
      <summary>
        {props.title} ({props.libraries.length})
      </summary>
      <table class="details-table">
        <thead>
          <tr>
            <th>Library</th>
            <th>Version</th>
            <th>Licence</th>
          </tr>
        </thead>
        <tbody>
          <For each={props.libraries}>
            {(library) => (
              <tr>
                <td>
                  <Link href={library.url} label={library.name} />
                </td>
                <td>{library.version}</td>
                <td>
                  <Show
                    when={library.textsUrl}
                    fallback={
                      <button
                        class="link-button"
                        title="Show the licence texts"
                        onClick={() => setSelected(library)}
                      >
                        {library.license ?? "not specified"}
                      </button>
                    }
                  >
                    {(url) => (
                      <Link
                        href={url()}
                        label={library.license ?? "not specified"}
                      />
                    )}
                  </Show>
                </td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
      <Show when={selected()} keyed>
        {(library) => (
          <LicenseDialog
            library={library}
            loadTexts={props.loadTexts}
            onClose={() => setSelected(null)}
          />
        )}
      </Show>
    </details>
  );
}

export default function About() {
  // fetched again after a reconnect: the service may have been updated
  const [about] = createResource(connected, fetchAbout);
  // reading a failed resource throws
  const info = () => (about.error ? undefined : about.latest);

  return (
    <div class="page">
      <div class="card">
        <h3>AES67 Virtual Sound Card</h3>
        <table class="details-table">
          <tbody>
            <Row label="Version">
              <td>
                <Switch fallback="–">
                  <Match when={about.error}>
                    <span class="level-error">
                      unavailable: {String(about.error?.message)}
                    </span>
                  </Match>
                  <Match when={info()}>{(it) => it().version}</Match>
                </Switch>
              </td>
            </Row>
            <Row label="Licence">
              <td>
                <Link
                  href={LICENSE_URL}
                  label="GNU Affero General Public License, version 3 or later"
                />
              </td>
            </Row>
            <Row label="Source code">
              <td>
                <Link href={SOURCE_URL} label={SOURCE_URL} />
              </td>
            </Row>
          </tbody>
        </table>
      </div>
      <p class="about-note">
        The virtual sound card is built from these open source libraries:
      </p>
      <Show when={info()}>
        {(it) => (
          <Libraries
            title="Application"
            libraries={it().libraries}
            loadTexts={fetchLicenseTexts}
          />
        )}
      </Show>
      <Libraries
        title="Web UI"
        libraries={WEB_UI.libraries}
        loadTexts={async () => WEB_UI.texts}
      />
    </div>
  );
}
