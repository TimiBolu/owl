import type { ButtonHTMLAttributes } from "react";
import { CONTROL, cx } from "./classes";

type Variant = "plain" | "primary" | "quiet" | "link";

const LOOK: Record<Variant, string> = {
  plain: CONTROL,
  primary:
    "rounded-md border border-accent bg-accent px-2.5 py-1 font-medium text-paper " +
    "enabled:hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50",
  // For the small "×" beside a thing it removes.
  quiet: "rounded px-1.5 leading-tight text-soft enabled:hover:text-bad disabled:opacity-50",
  link: "rounded-sm text-left text-accent underline underline-offset-2 enabled:hover:opacity-80",
};

interface Props extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: Variant;
}

/** A button. It does not submit a form unless `type="submit"` says so. */
export function Button({ variant = "plain", type = "button", className, ...rest }: Props) {
  return <button type={type} className={cx(LOOK[variant], className)} {...rest} />;
}
