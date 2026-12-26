import { Suspense, Switch, Match, For, lazy } from "solid-js";
import Receivers from "./components/Receivers/Receivers";
import Senders from "./components/Senders/Senders";
import Config from "./components/Config/Config";
import Overview from "./components/Overview/Overview";
import Clock from "./components/Clock/Clock";
import Routing from "./components/Routing/Routing";
import { ThemeToggle } from "./theme";
import "./App.css";
import { running } from "./vscState";
import { monitoring, now } from "./monitoring";
import { deviceStatus } from "./status";
import { StatusDot } from "./components/Status";
import { connected } from "./worterbuch";
import Indicator from "./components/Indicator";
import { useNavigate } from "@solidjs/router";
import { AddReceiverButton, AddSenderButton } from "./components/AddStream";
import Notifications from "./components/Notifications";
import ChannelNamesBanner from "./components/ChannelNamesBanner";

// loaded on demand: it contains the licence texts of the web UI's libraries
const About = lazy(() => import("./components/About/About"));

export type Page =
  | "overview"
  | "tx"
  | "rx"
  | "routing"
  | "clock"
  | "config"
  | "about";

const pages: { page: Page; path: string; label: string }[] = [
  { page: "overview", path: "/", label: "Overview" },
  { page: "tx", path: "/tx", label: "Senders" },
  { page: "rx", path: "/rx", label: "Receivers" },
  { page: "routing", path: "/routing", label: "Routing" },
  { page: "clock", path: "/clock", label: "Clock" },
  { page: "config", path: "/config", label: "Config" },
  { page: "about", path: "/about", label: "About" },
];

/** The audio device's state; its reasons and name as the tooltip. */
function DeviceIndicator() {
  const status = () => deviceStatus(monitoring.device, running(), now());
  const title = () =>
    [monitoring.device.info?.name, ...status().reasons.map((it) => it.text)]
      .filter((it) => it)
      .join(" · ");
  return (
    <span class="icon-label" title={title()}>
      <StatusDot level={status().level} />
      <span>Device</span>
    </span>
  );
}

/** `streamId` selects a sender or receiver on their pages. */
export default function App(props: { page: Page; streamId?: string }) {
  const navigate = useNavigate();

  return (
    <>
      <div class="header">
        <ul class="main-menu">
          <For each={pages}>
            {(page) => (
              <li
                classList={{ selected: props.page === page.page }}
                onClick={() => navigate(page.path)}
              >
                {page.label}
              </li>
            )}
          </For>
        </ul>
        <Switch>
          <Match when={props.page === "tx"}>
            <AddSenderButton />
          </Match>
          <Match when={props.page === "rx"}>
            <AddReceiverButton />
          </Match>
        </Switch>
        <div class="spacer"></div>
        <div class="header-status">
          <Indicator onLabel="Service" offLabel="Service" on={connected} />
          <Indicator onLabel="VSC" offLabel="VSC" on={running} />
          <DeviceIndicator />
          <ThemeToggle />
        </div>
      </div>
      <ChannelNamesBanner />
      <div class="tab">
        <Suspense fallback={<div class="loader">Loading...</div>}>
          <Switch>
            <Match when={props.page === "overview"}>
              <Overview />
            </Match>
            <Match when={props.page === "tx"}>
              <Senders select={props.streamId} />
            </Match>
            <Match when={props.page === "rx"}>
              <Receivers select={props.streamId} />
            </Match>
            <Match when={props.page === "routing"}>
              <Routing />
            </Match>
            <Match when={props.page === "clock"}>
              <Clock />
            </Match>
            <Match when={props.page === "config"}>
              <Config />
            </Match>
            <Match when={props.page === "about"}>
              <About />
            </Match>
          </Switch>
        </Suspense>
      </div>
      <Notifications />
    </>
  );
}
