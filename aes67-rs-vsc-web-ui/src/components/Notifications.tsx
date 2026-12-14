import { For } from "solid-js";
import { IoClose } from "solid-icons/io";
import { dismiss, notifications } from "../notifications";

/** The errors to show to the user, in the bottom right corner. */
export default function Notifications() {
  return (
    <div class="notifications" role="alert">
      <For each={notifications()}>
        {(notification) => (
          <div class="card notification">
            <div class="notification-text">
              <strong>{notification.title}</strong>
              <span>{notification.message}</span>
            </div>
            <button
              class="icon-button"
              title="Dismiss"
              on:click={() => dismiss(notification.id)}
            >
              <IoClose />
            </button>
          </div>
        )}
      </For>
    </div>
  );
}
