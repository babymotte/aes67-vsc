import { createEffect, createSignal } from "solid-js";
import { connected, subscribe } from "./worterbuch";
import { fetchAppName } from "./api";

const [appName, setAppName] = createSignal<string | null>(null);
const [running, setRunning] = createSignal<boolean>(false);

export function VscState() {
  createEffect(() => {
    if (connected()) {
      fetchAppName()
        .then((name) => {
          setAppName(name);
        })
        .catch((error) => {
          console.error("Error fetching app name:", error);
        });
    } else {
      setAppName(null);
    }
  });

  createEffect(() => {
    const an = appName();
    if (an) {
      console.log("App name changed:", an);
      subscribe<boolean>(`${an}/running`, (val) => {
        console.log("VSC running:", val.value);
        setRunning(val.value || false);
      });
    }
  });

  return null;
}

/** The application name of the ALSA binary; only it has a tick and a send delay. */
const ALSA_APP_NAME = "aes67-alsa-vsc";
const alsaMode = () => appName() === ALSA_APP_NAME;

export { alsaMode, appName, running };
