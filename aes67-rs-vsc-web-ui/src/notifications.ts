/*
 * Errors to show to the user, e.g. why a stream could not be started. They stay until dismissed.
 */
import { createSignal } from "solid-js";

export type Notification = { id: number; title: string; message: string };

const [notifications, setNotifications] = createSignal<Notification[]>([]);
export { notifications };

let nextId = 0;

/** Show an error, e.g. one thrown by a function in `api.ts`, whose message is the agent's reason. */
export function showError(title: string, error: unknown) {
  console.error(title, error);
  const message = error instanceof Error ? error.message : String(error);
  // the same error again, e.g. after clicking a button twice, is not shown twice
  if (
    notifications().some((it) => it.title === title && it.message === message)
  ) {
    return;
  }
  setNotifications((list) => [...list, { id: nextId++, title, message }]);
}

export function dismiss(id: number) {
  setNotifications((list) => list.filter((it) => it.id !== id));
}
