import { createEffect, createSignal, type Accessor } from "solid-js";
import { set, subscribe } from "./worterbuch";
import type { Value } from "worterbuch-js";
import { appName } from "./vscState";

export function createWbSignal<T, V extends Value>(
  path: string,
  defaultValue: T,
  conversion?: [(to: T) => V, (from: V) => T],
): [Accessor<T>, (newValue: T) => Promise<void>] {
  const [value, setValue] = createSignal<T>(defaultValue);

  createEffect(() => {
    subscribe<V>(
      `${appName()}${path}`,
      (n) => {
        // 0 and false are values, an empty string is not
        if (n.value != null && n.value !== "") {
          const v = n.value;
          setValue((_) => (conversion ? conversion[1](v) : (v as T)));
        } else {
          setValue((_) => defaultValue);
        }
      },
      false,
    );
  });

  return [
    value,
    // resolves once the server has stored the value
    async (newValue) => {
      await set(
        `${appName()}${path}`,
        conversion ? conversion[0](newValue) : (newValue as unknown as V),
      );
    },
  ] as const;
}

export function invalidIP(value: string): boolean {
  return !/^((25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])$/.test(
    value,
  );
}

export function invalidPort(value: string): boolean {
  let port = parseInt(value, 10);
  return port < 1024 || port > 65535;
}

export function invalidLinkOffset(value: string): boolean {
  let offset = parseInt(value, 10);
  return offset < 0 || offset > 65536;
}

export function invalidRtpOffset(value: string): boolean {
  let offset = parseInt(value, 10);
  return offset < 0 || offset > 65536;
}

export function invalidChannels(value: string): boolean {
  let channels = parseInt(value, 10);
  return channels < 1 || channels > 64;
}

export function invalidPacketTime(value: string): boolean {
  let packetTime = parseFloat(value);
  return (
    packetTime != 4.0 &&
    packetTime != 2.0 &&
    packetTime != 1.0 &&
    packetTime != 0.25 &&
    packetTime != 0.125
  );
}

export function invalidSampleFormat(value: string): boolean {
  return value != "L16" && value != "L24";
}

/** For a modal dialog's `onClick`: closes it when the click was outside of it. */
export function closeOnBackdropClick(
  e: MouseEvent & { currentTarget: HTMLDialogElement },
) {
  // a click on the backdrop targets the dialog, but lies outside its box
  const box = e.currentTarget.getBoundingClientRect();
  const outside =
    e.clientX < box.left ||
    e.clientX > box.right ||
    e.clientY < box.top ||
    e.clientY > box.bottom;
  if (e.target === e.currentTarget && outside) {
    e.currentTarget.close();
  }
}
