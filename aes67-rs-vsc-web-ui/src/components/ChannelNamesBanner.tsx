import { createSignal, Show } from "solid-js";
import { applyChannelNames } from "../api";
import { showError } from "../notifications";
import { createWbSignal } from "../utils";

/**
 * Tells that applications still see old channel names after the routing, a stream's name or a channel
 * label changed. The backend applies new names by itself unless that would interrupt audio.
 */
export default function ChannelNamesBanner() {
  const [outdated] = createWbSignal<boolean, boolean>(
    "/device/channelNamesOutdated",
    false,
  );
  const [applying, setApplying] = createSignal(false);

  const apply = () => {
    setApplying(true);
    applyChannelNames()
      .catch((err) => showError("Could not apply the channel names", err))
      .finally(() => setApplying(false));
  };

  return (
    <Show when={outdated()}>
      <div class="banner" role="status">
        <span>
          Applications still see the old channel names, because the device is in
          use. Applying the new ones briefly interrupts their audio, and
          connections made by hand have to be made again. The network streams
          keep running.
        </span>
        <button disabled={applying()} onClick={apply}>
          Apply names
        </button>
      </div>
    </Show>
  );
}
