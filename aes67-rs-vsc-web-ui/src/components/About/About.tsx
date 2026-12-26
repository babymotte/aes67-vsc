import { createResource, For, Match, Show, Switch } from "solid-js";
import { fetchAbout, type Library } from "../../api";
import { connected } from "../../worterbuch";
import { Row } from "../DetailsTable";

/** Generated from package-lock.json when the web UI is built, see vite.config.ts. */
declare const __WEB_UI_LIBRARIES__: Library[];

const SOURCE_URL = "https://github.com/babymotte/aes67-vsc";
const LICENSE_URL = "https://www.gnu.org/licenses/agpl-3.0.html";

function Link(props: { href: string; label: string }) {
  return (
    <a href={props.href} target="_blank" rel="noreferrer">
      {props.label}
    </a>
  );
}

function Libraries(props: { title: string; libraries: Library[] }) {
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
                <td>{library.license ?? "not specified"}</td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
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
        {(it) => <Libraries title="Application" libraries={it().libraries} />}
      </Show>
      <Libraries title="Web UI" libraries={__WEB_UI_LIBRARIES__} />
    </div>
  );
}
