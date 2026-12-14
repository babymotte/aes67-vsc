import {
  createEffect,
  createSignal,
  For,
  Match,
  Suspense,
  Switch,
  useTransition,
  type Accessor,
  type Setter,
} from "solid-js";
import { pSubscribe } from "../../worterbuch";
import { appName } from "../../vscState";
import {
  sortReceivers,
  transceiverID,
  transceiverLabel,
} from "../../utils";
import Editor from "./Editor";
import { ReceiverStatus } from "../StreamStatus";
import { StatusDot } from "../Status";
import { monitoring, now } from "../../monitoring";
import { receiverStatus } from "../../status";

/** `select`: the ID of the receiver to show first. */
export default function Receivers(props: {
  tabSignal: [Accessor<number>, Setter<number>];
  select?: string;
}) {
  const [tab, setTab] = props.tabSignal;
  const [pending, start] = useTransition();
  const [receivers, setReceivers] = createSignal<Map<string, string>>(
    new Map(),
  );
  const [sortedReceivers, setSortedReceivers] = createSignal<
    [string, string][]
  >([]);
  const updateTab = (index: number) => () => start(() => setTab(index));

  createEffect(() => {
    pSubscribe(`${appName()}/config/rx/?/name`, setReceivers);
  });

  createEffect(() => {
    setSortedReceivers(sortReceivers(Array.from(receivers().entries())));
  });

  createEffect(() => {
    if (tab() >= sortedReceivers().length) {
      setTimeout(() => setTab(sortedReceivers().length - 1), 100);
    }
  });

  let selected = false;
  createEffect(() => {
    if (selected || props.select == null) {
      return;
    }
    const index = sortedReceivers().findIndex(
      (it) => transceiverID(it) === props.select,
    );
    if (index >= 0) {
      selected = true;
      setTab(index);
    }
  });

  function ReceiverTab(props: {
    receiver: [string, string];
    index: Accessor<number>;
  }) {
    const status = () =>
      receiverStatus(monitoring.rx[transceiverID(props.receiver)], now());
    return (
      <li
        classList={{ selected: tab() === props.index() }}
        onClick={updateTab(props.index())}
      >
        <span class="icon-label" style={{ "justify-content": "start" }}>
          <StatusDot level={status().level} />
          {transceiverLabel(props.receiver)}
        </span>
      </li>
    );
  }

  return (
    <div class="tab-content">
      <div class="sub-menu">
        <ul>
          <For each={sortedReceivers()}>
            {(receiver, index) => (
              <ReceiverTab receiver={receiver} index={index} />
            )}
          </For>
        </ul>
      </div>
      <div class="main-view" classList={{ pending: pending() }}>
        <Suspense fallback={<div class="loader">Loading...</div>}>
          <Switch>
            <For each={sortedReceivers()}>
              {(receiver, index) => (
                <Match when={tab() === index()}>
                  <div class="stream-page">
                    <ReceiverStatus id={transceiverID(receiver)} />
                    <Editor receiver={receiver} />
                  </div>
                </Match>
              )}
            </For>
          </Switch>
        </Suspense>
      </div>
    </div>
  );
}
