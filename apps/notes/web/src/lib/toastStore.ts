// Short messages shown over the page. A store and not a context, so that
// the query client, which lives outside React, can raise one too.

export type ToastKind = "error" | "info";

export interface Toast {
  id: number;
  kind: ToastKind;
  message: string;
}

const SHOWN_FOR_MS = 7000;

let toasts: readonly Toast[] = [];
let nextId = 1;
const listeners = new Set<() => void>();

function set(next: readonly Toast[]): void {
  toasts = next;
  for (const listener of listeners) listener();
}

export function subscribeToToasts(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function currentToasts(): readonly Toast[] {
  return toasts;
}

export function dismissToast(id: number): void {
  set(toasts.filter((toast) => toast.id !== id));
}

export function toast(message: string, kind: ToastKind = "error"): void {
  // The same message twice in a row is shown once.
  if (toasts.some((shown) => shown.message === message)) return;
  const id = nextId++;
  set([...toasts, { id, kind, message }]);
  setTimeout(() => {
    dismissToast(id);
  }, SHOWN_FOR_MS);
}
