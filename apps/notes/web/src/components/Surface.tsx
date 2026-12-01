import type { HTMLAttributes, ReactNode } from "react";
import { cx } from "./classes";

/** A white (or, in the dark, slightly lifted) panel with a hairline border. */
export function Card({ className, ...rest }: HTMLAttributes<HTMLElement>) {
  return <section className={cx("rounded-xl border border-line bg-card p-4", className)} {...rest} />;
}

/** The small capital heading over a part of a panel. */
export function Heading({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <h3 className={cx("mb-1.5 text-[11px] font-semibold tracking-[0.08em] text-soft uppercase", className)}>
      {children}
    </h3>
  );
}

export function Tag({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <span
      className={cx(
        "inline-flex items-center gap-0.5 rounded-full bg-accent-soft px-2 py-px text-xs text-accent",
        className,
      )}
    >
      {children}
    </span>
  );
}

export function Badge({ children, warn = false }: { children: ReactNode; warn?: boolean }) {
  return (
    <span
      className={cx(
        "ml-1.5 inline-block rounded border px-1.5 py-px align-middle text-[11px] font-normal",
        warn ? "border-bad text-bad" : "border-line text-soft",
      )}
    >
      {children}
    </span>
  );
}

export function Muted({ children, className }: { children: ReactNode; className?: string }) {
  return <p className={cx("text-[13px] text-soft", className)}>{children}</p>;
}
