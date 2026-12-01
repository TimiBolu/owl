import { type BackendName, isBackendName } from "../api/backends";
import type { NoteFilters } from "../api/types";

export const PAGE_SIZE = 6;
export const DEFAULT_USER = "ada";
export const DEFAULT_DEPTH = 3;
export const MAX_DEPTH = 5;

export const VIEWS = ["notes", "search", "insights", "activity", "console", "benchmarks"] as const;
export type View = (typeof VIEWS)[number];

/** What the note pane is doing: showing a note, a new one, or an edit. */
export type Mode = "read" | "new" | "edit";

/** Everything the page remembers. All of it is kept in the address. */
export interface AppState {
  backend: BackendName;
  user: string;
  view: View;
  filters: NoteFilters;
  offset: number;
  note: string | null;
  mode: Mode;
  /** The text searched for. */
  q: string;
  /** Search only the picked notebook and those below it. */
  within: boolean;
  /** How far to follow links from the open note. */
  depth: number;
}

export const NO_FILTERS: NoteFilters = { notebook: null, tag: null, author: null, pinned: null };

export function initialState(backend: BackendName): AppState {
  return {
    backend,
    user: DEFAULT_USER,
    view: "notes",
    filters: NO_FILTERS,
    offset: 0,
    note: null,
    mode: "read",
    q: "",
    within: false,
    depth: DEFAULT_DEPTH,
  };
}

function whole(text: string | null, fallback: number, least: number, most: number): number {
  if (text === null || !/^\d+$/.test(text)) return fallback;
  return Math.max(least, Math.min(most, Number(text)));
}

/**
 * The state an address stands for. Anything missing or not understood
 * takes its default, so a hand-edited address never breaks the page.
 */
export function parseState(search: string, defaultBackend: BackendName): AppState {
  const params = new URLSearchParams(search);
  const start = initialState(defaultBackend);
  const text = (name: string) => params.get(name) || null;

  const backend = params.get("backend");
  const view = params.get("view");
  const note = text("note");
  const q = params.get("q")?.trim() ?? "";
  const modeText = params.get("mode");
  let mode: Mode = "read";
  if (modeText === "new") mode = "new";
  else if (modeText === "edit" && note !== null) mode = "edit";

  let chosen: View = VIEWS.find((name) => name === view) ?? "notes";
  if (chosen === "search" && q === "") chosen = "notes";

  return {
    backend: isBackendName(backend) ? backend : start.backend,
    user: text("user") ?? DEFAULT_USER,
    view: chosen,
    filters: {
      notebook: text("notebook"),
      tag: text("tag"),
      author: text("author"),
      pinned: params.get("pinned") === "true" ? true : null,
    },
    offset: whole(params.get("offset"), 0, 0, 100000),
    note: mode === "new" ? null : note,
    mode,
    q,
    within: params.get("within") === "true",
    depth: whole(params.get("depth"), DEFAULT_DEPTH, 1, MAX_DEPTH),
  };
}

/** The address for a state: "" or "?name=value&...". Defaults are left out. */
export function serializeState(state: AppState, defaultBackend: BackendName): string {
  const params = new URLSearchParams();
  const set = (name: string, value: string | null, unless: string | null = null) => {
    if (value !== null && value !== "" && value !== unless) params.set(name, value);
  };
  set("backend", state.backend, defaultBackend);
  set("user", state.user, DEFAULT_USER);
  set("view", state.view, "notes");
  set("notebook", state.filters.notebook);
  set("tag", state.filters.tag);
  set("author", state.filters.author);
  if (state.filters.pinned === true) params.set("pinned", "true");
  if (state.offset > 0) params.set("offset", String(state.offset));
  if (state.mode !== "new") set("note", state.note);
  set("mode", state.mode, "read");
  set("q", state.q);
  if (state.within) params.set("within", "true");
  if (state.depth !== DEFAULT_DEPTH) params.set("depth", String(state.depth));
  const text = params.toString();
  return text ? `?${text}` : "";
}

export function hasFilters(filters: NoteFilters): boolean {
  return Object.values(filters).some((value) => value !== null);
}

// ------------------------------------------------------------ transitions
// Each gives the next state and leaves the one it was given alone.

/** Change the filters: back to the first page of the note list. */
export function withFilters(state: AppState, change: Partial<NoteFilters>): AppState {
  return { ...state, view: "notes", offset: 0, filters: { ...state.filters, ...change } };
}

export function withView(state: AppState, view: View): AppState {
  return { ...state, view };
}

export function withNoteOpen(state: AppState, note: string): AppState {
  return { ...state, view: "notes", note, mode: "read" };
}

export function withNoteClosed(state: AppState): AppState {
  return { ...state, note: null, mode: "read" };
}

export function withNewNote(state: AppState): AppState {
  return { ...state, view: "notes", note: null, mode: "new" };
}

export function withEditing(state: AppState, editing: boolean): AppState {
  if (state.note === null) return { ...state, mode: "read" };
  return { ...state, mode: editing ? "edit" : "read" };
}

/** Move a page newer (-1) or older (+1), never before the first. */
export function withPage(state: AppState, pages: number): AppState {
  return { ...state, offset: Math.max(0, state.offset + pages * PAGE_SIZE) };
}

export function withSearch(state: AppState, q: string): AppState {
  const text = q.trim();
  if (text === "") return state;
  return { ...state, view: "search", q: text, within: false };
}

/** The first page with nothing chosen: what the title of the page leads to. */
export function withHome(state: AppState): AppState {
  return { ...state, view: "notes", filters: NO_FILTERS, offset: 0, note: null, mode: "read" };
}
