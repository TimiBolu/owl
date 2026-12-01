import { messageOf } from "../api/client";
import { Button } from "./Button";
import { cx } from "./classes";

/** Shown while an answer is on its way. */
export function Loading({ what = "Loading", className }: { what?: string; className?: string }) {
  return (
    <p role="status" className={cx("animate-pulse text-[13px] text-soft", className)}>
      {what}…
    </p>
  );
}

/** A request that failed, in the server's words, with a way to ask again. */
export function Failure({ error, onRetry, className }: { error: unknown; onRetry?: () => void; className?: string }) {
  return (
    <div role="alert" className={cx("rounded-md border border-bad/40 bg-bad/5 px-3 py-2 text-[13px] text-bad", className)}>
      <p className="break-words">{messageOf(error)}</p>
      {onRetry && (
        <Button className="mt-2 text-ink" onClick={onRetry}>
          Try again
        </Button>
      )}
    </div>
  );
}
