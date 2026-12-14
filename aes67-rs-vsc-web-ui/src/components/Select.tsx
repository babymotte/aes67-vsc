import { children, createEffect, JSX, splitProps } from "solid-js";

type SelectProps = Omit<
  JSX.SelectHTMLAttributes<HTMLSelectElement>,
  "value"
> & {
  value: string | undefined;
};

/**
 * A `<select>` that keeps showing its value when its options change. A plain one is only told its value when
 * that changes: options that are added later, e.g. once the network interfaces are known, or removed make the
 * browser select whichever option comes first, while the value stays what it was.
 */
export default function Select(props: SelectProps) {
  const [local, rest] = splitProps(props, ["value", "children"]);
  const options = children(() => local.children);
  let select!: HTMLSelectElement;
  // runs after the options have been rendered
  createEffect(() => {
    options();
    select.value = local.value ?? "";
  });
  return (
    <select ref={select} {...rest}>
      {options()}
    </select>
  );
}
