import type { NoteFilters } from "./types";

/** The parts of the data a change can make stale. */
export type Area =
  | "health"
  | "seed"
  | "queries"
  | "users"
  | "tags"
  | "notebooks"
  | "notes"
  | "search"
  | "stats"
  | "activity"
  | "catalogue";

const ROOT = "notes-app";

/**
 * Query keys. Each begins with the backend's base URL and the user, so
 * that switching either asks again instead of showing another's answer.
 */
export function keysFor(base: string, user: string) {
  const key = (area: Area, ...rest: unknown[]) => [ROOT, base, user, area, ...rest] as const;
  return {
    health: () => key("health"),
    queries: () => key("queries"),
    users: () => key("users"),
    tags: () => key("tags"),
    notebooks: () => key("notebooks"),
    noteList: (filters: NoteFilters, offset: number, limit: number) => key("notes", "list", filters, offset, limit),
    note: (id: string) => key("notes", "one", id),
    graph: (id: string, depth: number) => key("notes", "one", id, "graph", depth),
    search: (q: string, k: number, notebook: string | null) => key("search", q, k, notebook),
    stats: () => key("stats"),
    activity: (limit: number) => key("activity", limit),
    catalogue: () => key("catalogue"),
  };
}

/** Seeding is once for a backend, whoever is using it. */
export const seedKey = (base: string) => [ROOT, base, "seed"] as const;

/** Whether a key belongs to one of these areas of one backend, for any user. */
export function inAreas(base: string, areas: readonly Area[]) {
  return (queryKey: readonly unknown[]): boolean =>
    queryKey[0] === ROOT && queryKey[1] === base && areas.includes(queryKey[3] as Area);
}
