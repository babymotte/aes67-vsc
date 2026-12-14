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
  sortSenders,
  transceiverID,
  transceiverLabel,
} from "../../utils";
import Editor from "./Editor";
import { SenderStatus } from "../StreamStatus";
import { StatusDot } from "../Status";
import { monitoring, now } from "../../monitoring";
import { senderStatus } from "../../status";

/** `select`: the ID of the sender to show first. */
export default function Senders(props: {
  tabSignal: [Accessor<number>, Setter<number>];
  select?: string;
}) {
  const [tab, setTab] = props.tabSignal;
  const [pending, start] = useTransition();
  const [senders, setSenders] = createSignal<Map<string, string>>(new Map());
  const [sortedSenders, setSortedSenders] = createSignal<[string, string][]>(
    [],
  );
  const updateTab = (index: number) => () => start(() => setTab(index));

  createEffect(() => {
    pSubscribe(`${appName()}/config/tx/?/name`, setSenders);
  });

  createEffect(() => {
    setSortedSenders(sortSenders(Array.from(senders().entries())));
  });

  createEffect(() => {
    if (tab() >= sortedSenders().length) {
      setTimeout(() => setTab(sortedSenders().length - 1), 100);
    }
  });

  let selected = false;
  createEffect(() => {
    if (selected || props.select == null) {
      return;
    }
    const index = sortedSenders().findIndex(
      (it) => transceiverID(it) === props.select,
    );
    if (index >= 0) {
      selected = true;
      setTab(index);
    }
  });

  function SenderTab(props: {
    sender: [string, string];
    index: Accessor<number>;
  }) {
    const status = () =>
      senderStatus(monitoring.tx[transceiverID(props.sender)], now());
    return (
      <li
        classList={{ selected: tab() === props.index() }}
        onClick={updateTab(props.index())}
      >
        <span class="icon-label" style={{ "justify-content": "start" }}>
          <StatusDot level={status().level} />
          {transceiverLabel(props.sender)}
        </span>
      </li>
    );
  }

  return (
    <div class="tab-content">
      <div class="sub-menu">
        <ul>
          <For each={sortedSenders()}>
            {(sender, index) => <SenderTab sender={sender} index={index} />}
          </For>
        </ul>
      </div>
      <div class="main-view" classList={{ pending: pending() }}>
        <Suspense fallback={<div class="loader">Loading...</div>}>
          <Switch>
            <For each={sortedSenders()}>
              {(sender, index) => (
                <Match when={tab() === index()}>
                  <div class="stream-page">
                    <SenderStatus id={transceiverID(sender)} />
                    <Editor sender={sender} />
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
