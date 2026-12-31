/*
 * Building blocks for the label/value tables of the status pages.
 */
import { For, Show, type JSX } from "solid-js";
import type { Leg } from "../monitoring";
import type { Assessment } from "../status";
import { StatusDot } from "./Status";

export const fixed = (
  value: number | null | undefined,
  digits: number,
  unit: string,
) => (value == null ? "–" : `${value.toFixed(digits)} ${unit}`);

export const integer = (value: number | null | undefined, unit: string) =>
  value == null ? "–" : `${value} ${unit}`;

/** A time in ns, shown in µs with one decimal from four digits on. */
export const nanos = (value: number | null | undefined) => {
  if (value == null) {
    return "–";
  }
  const ns = Math.round(value);
  return Math.abs(ns) >= 1000 ? `${(ns / 1000).toFixed(1)} µs` : `${ns} ns`;
};

export function Row(props: { label: string; children: JSX.Element }) {
  return (
    <tr>
      <th>{props.label}</th>
      {props.children}
    </tr>
  );
}

/** One column per leg, `cell` renders a leg's value. */
export function LegRow(props: {
  label: string;
  legs: Leg[];
  cell: (leg: Leg) => JSX.Element;
}) {
  return (
    <Row label={props.label}>
      <For each={props.legs}>{(leg) => <td>{props.cell(leg)}</td>}</For>
    </Row>
  );
}

/** The header of a table with one column per leg. */
export function LegHeader(props: { legs: Leg[] }) {
  return (
    <thead>
      <tr>
        <th />
        <For each={props.legs}>{(leg) => <th>{leg}</th>}</For>
      </tr>
    </thead>
  );
}

/** A dot with a label. */
export function Labeled(props: {
  level: Assessment["level"];
  children: JSX.Element;
}) {
  return (
    <span class="icon-label" style={{ "justify-content": "start" }}>
      <StatusDot level={props.level} />
      {props.children}
    </span>
  );
}

/** A status row: the level and its reasons, or "ok". */
export function StatusRow(props: { status: Assessment }) {
  return (
    <Row label="Status">
      <td class="status-text">
        <Labeled level={props.status.level}>
          <Show when={props.status.reasons.length > 0} fallback="ok">
            {props.status.reasons.map((it) => it.text).join(", ")}
          </Show>
        </Labeled>
      </td>
    </Row>
  );
}

/** Whether a leg is up, as a dot with a label. */
export function LegUp(props: { up: boolean | null | undefined }) {
  return (
    <Labeled
      level={
        props.up === true ? "ok" : props.up === false ? "error" : "neutral"
      }
    >
      {props.up == null ? "unknown" : props.up ? "up" : "down"}
    </Labeled>
  );
}
