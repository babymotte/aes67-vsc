import type { Accessor } from "solid-js";
import { StatusDot } from "./Status";

export default function Indicator(props: {
  onLabel: string;
  offLabel: string;
  on: Accessor<boolean>;
}) {
  return (
    <span class="icon-label">
      <StatusDot level={props.on() ? "ok" : "error"} />
      <span>{props.on() ? props.onLabel : props.offLabel}</span>
    </span>
  );
}
