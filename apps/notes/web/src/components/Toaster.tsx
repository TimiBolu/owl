import { useSyncExternalStore } from "react";
import { currentToasts, dismissToast, subscribeToToasts } from "../lib/toastStore";

/** The messages raised with `toast()`, at the bottom right. */
export function Toaster() {
  const toasts = useSyncExternalStore(subscribeToToasts, currentToasts);
  return (
    <div
      aria-live="polite"
      className="pointer-events-none fixed right-4 bottom-4 z-50 flex max-w-[min(480px,calc(100vw-2rem))] flex-col gap-2"
    >
      {toasts.map((toast) => (
        <div
          key={toast.id}
          role={toast.kind === "error" ? "alert" : "status"}
          className="pointer-events-auto flex items-start gap-3 rounded-lg bg-ink px-3.5 py-2.5 text-paper shadow-xl"
        >
          <p className="min-w-0 flex-1 break-words">{toast.message}</p>
          <button
            type="button"
            className="rounded px-1 text-paper/70 hover:text-paper"
            aria-label="Dismiss this message"
            onClick={() => {
              dismissToast(toast.id);
            }}
          >
            ×
          </button>
        </div>
      ))}
    </div>
  );
}
