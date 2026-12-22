import type { Accessor } from "solid-js";
import { Show } from "solid-js";
import { createWbSignal, invalidIP, invalidPort } from "../utils";
import { appName } from "../vscState";
import { pDelete } from "../worterbuch";

/** The legs of a stream; the secondary one is only used for redundant (SMPTE ST 2022-7) streams. */
export type Leg = "primary" | "secondary";

/** A field's value and its setter, which resolves once the value is stored. */
type Field = [Accessor<string>, (value: string) => Promise<void>];

function portSignal(path: string): Field {
  return createWbSignal<string, number>(path, "0", [
    (s) => parseInt(s, 10) || 0,
    (n) => n.toString(),
  ]);
}

/** An optional port: empty removes it from the configuration. */
function optionalPortSignal(path: string): Field {
  const [value, setValue] = createWbSignal<string, number>(path, "", [
    (s) => parseInt(s, 10) || 0,
    (n) => n.toString(),
  ]);
  return [
    value,
    (s) => (s.trim() === "" ? pDelete(`${appName()}${path}`) : setValue(s)),
  ];
}

/** A leg's address fields. A secondary leg without an IP is not configured and therefore valid. */
export type LegFields = {
  leg: Leg;
  ip: Field;
  port: Field;
  origin?: Field;
  /** Receivers only; empty for the RTP port + 1. */
  rtcpPort?: Field;
};

const invalidOptionalPort = (value: string) =>
  value.trim() !== "" && invalidPort(value);

export function legConfigured(fields: LegFields): boolean {
  return fields.leg === "primary" || fields.ip[0]().trim() !== "";
}

export function legInvalid(fields: LegFields): boolean {
  if (!legConfigured(fields)) {
    return false;
  }
  return (
    invalidIP(fields.ip[0]()) ||
    invalidPort(fields.port[0]()) ||
    (fields.origin != null && invalidIP(fields.origin[0]())) ||
    (fields.rtcpPort != null && invalidOptionalPort(fields.rtcpPort[0]()))
  );
}

export function receiverLegFields(id: string, leg: Leg): LegFields {
  const base = `/config/rx/${id}/source/${leg}`;
  return {
    leg,
    ip: createWbSignal<string, string>(`${base}/ip`, ""),
    port: portSignal(`${base}/port`),
    origin: createWbSignal<string, string>(`${base}/origin`, ""),
    rtcpPort: optionalPortSignal(`${base}/rtcpPort`),
  };
}

export function senderLegFields(id: string, leg: Leg): LegFields {
  const base = `/config/tx/${id}/destination/${leg}`;
  return {
    leg,
    ip: createWbSignal<string, string>(`${base}/ip`, ""),
    port: portSignal(`${base}/port`),
  };
}

function legTitle(leg: Leg): string {
  return leg === "primary"
    ? "Primary Network"
    : "Secondary Network (ST 2022-7)";
}

function FieldInput(props: {
  id: string;
  label: string;
  field: Field;
  invalid: boolean;
  disabled: boolean;
  placeholder?: string;
  onChanged?: () => void;
}) {
  const [value, setValue] = props.field;
  return (
    <>
      <label class="key" for={props.id}>
        {props.label}
      </label>
      <input
        classList={{ invalid: props.invalid }}
        id={props.id}
        type="text"
        inputmode="numeric"
        value={value()}
        placeholder={props.placeholder}
        onChange={(e) =>
          setValue((e.target as HTMLInputElement).value).then(() =>
            props.onChanged?.(),
          )
        }
        disabled={props.disabled}
      />
    </>
  );
}

/** The address fields of one leg, with an IP / port label prefix such as "Source" or "Destination". */
export function LegEditor(props: {
  fields: LegFields;
  prefix: string;
  disabled: boolean;
  /** Called once a changed value is stored. */
  onChanged?: () => void;
}) {
  const leg = props.fields.leg;
  const configured = () => legConfigured(props.fields);
  return (
    <>
      <h3>{legTitle(leg)}</h3>
      <FieldInput
        id={`${leg}-ip`}
        label={`${props.prefix} IP:`}
        field={props.fields.ip}
        invalid={configured() && invalidIP(props.fields.ip[0]())}
        disabled={props.disabled}
        onChanged={props.onChanged}
      />
      <FieldInput
        id={`${leg}-port`}
        label={`${props.prefix} Port:`}
        field={props.fields.port}
        invalid={configured() && invalidPort(props.fields.port[0]())}
        disabled={props.disabled}
        onChanged={props.onChanged}
      />
      <Show when={props.fields.origin}>
        {(origin) => (
          <FieldInput
            id={`${leg}-origin`}
            label="Origin IP:"
            field={origin()}
            invalid={configured() && invalidIP(origin()[0]())}
            disabled={props.disabled}
            onChanged={props.onChanged}
          />
        )}
      </Show>
      <Show when={props.fields.rtcpPort}>
        {(rtcpPort) => (
          <FieldInput
            id={`${leg}-rtcp-port`}
            label="RTCP Port:"
            field={rtcpPort()}
            invalid={configured() && invalidOptionalPort(rtcpPort()[0]())}
            disabled={props.disabled}
            placeholder="RTP port + 1"
            onChanged={props.onChanged}
          />
        )}
      </Show>
    </>
  );
}
