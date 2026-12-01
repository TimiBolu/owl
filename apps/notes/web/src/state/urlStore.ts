// The address bar's query string as a store React can subscribe to.

const CHANGED = "notes:address";

export function subscribeToSearch(onChange: () => void): () => void {
  window.addEventListener("popstate", onChange);
  window.addEventListener(CHANGED, onChange);
  return () => {
    window.removeEventListener("popstate", onChange);
    window.removeEventListener(CHANGED, onChange);
  };
}

export function currentSearch(): string {
  return window.location.search;
}

/** Put a new query string in the address, as a new entry in the history. */
export function pushSearch(search: string): void {
  if (search === window.location.search) return;
  window.history.pushState(null, "", window.location.pathname + search + window.location.hash);
  window.dispatchEvent(new Event(CHANGED));
}
