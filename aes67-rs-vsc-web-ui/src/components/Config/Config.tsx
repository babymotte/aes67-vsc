import {
  createSignal,
  Match,
  Show,
  Suspense,
  Switch,
  useTransition,
} from "solid-js";
import VSC from "./VSC";
import Groups from "./Groups";
import Nmos from "./Nmos";
import { running } from "../../vscState";
import { createWbSignal } from "../../utils";

export default function Config() {
  const [tab, setTab] = createSignal(0);
  // only applications that publish an NMOS node have the tab
  const [nmosSupported] = createWbSignal<boolean, boolean>(
    "/nmos/supported",
    false,
  );
  const [pending, start] = useTransition();
  const updateTab = (index: number, disableWhenRunning: boolean) => () => {
    if (disableWhenRunning && running()) {
      return;
    }
    start(() => setTab(index));
  };

  return (
    <div class="tab-content">
      <div class="sub-menu">
        <ul>
          <li
            classList={{ selected: tab() === 0 }}
            onClick={updateTab(0, false)}
          >
            VSC
          </li>
          <li
            classList={{ selected: tab() === 1 }}
            onClick={updateTab(1, false)}
          >
            Channel groups
          </li>
          <Show when={nmosSupported()}>
            <li
              classList={{ selected: tab() === 2 }}
              onClick={updateTab(2, false)}
            >
              NMOS
            </li>
          </Show>
        </ul>
      </div>
      <div class="main-view" classList={{ pending: pending() }}>
        <Suspense fallback={<div class="loader">Loading...</div>}>
          <Switch>
            <Match when={tab() === 0}>
              <VSC />
            </Match>
            <Match when={tab() === 1}>
              <Groups />
            </Match>
            <Match when={tab() === 2 && nmosSupported()}>
              <Nmos />
            </Match>
          </Switch>
        </Suspense>
      </div>
    </div>
  );
}
