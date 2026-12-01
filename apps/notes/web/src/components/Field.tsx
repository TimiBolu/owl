import type { InputHTMLAttributes, ReactNode, SelectHTMLAttributes, TextareaHTMLAttributes } from "react";
import { CONTROL, cx } from "./classes";

export function TextInput({ className, ...rest }: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={cx(CONTROL, "min-w-0", className)} {...rest} />;
}

export function Select({ className, ...rest }: SelectHTMLAttributes<HTMLSelectElement>) {
  return <select className={cx(CONTROL, "min-w-0 max-w-full", className)} {...rest} />;
}

export function TextArea({ className, ...rest }: TextareaHTMLAttributes<HTMLTextAreaElement>) {
  return <textarea className={cx(CONTROL, "block w-full resize-y", className)} {...rest} />;
}

/** A control under its label. The label wraps the control, so a click on either reaches it. */
export function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <label className="mb-3 block">
      <span className="mb-0.5 block text-xs text-soft">{label}</span>
      {children}
    </label>
  );
}

/** A checkbox with its words beside it. */
export function Checkbox({ label, className, ...rest }: InputHTMLAttributes<HTMLInputElement> & { label: ReactNode }) {
  return (
    <label className={cx("inline-flex items-baseline gap-1.5 text-[13px]", className)}>
      <input type="checkbox" className="accent-accent" {...rest} />
      <span>{label}</span>
    </label>
  );
}
