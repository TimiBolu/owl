import { type ReactNode, useMemo, useState, useSyncExternalStore } from "react";
import { defaultBackend } from "../api/backends";
import { EXAMPLES } from "../features/console/examples";
import {
  type AppState,
  NO_FILTERS,
  parseState,
  serializeState,
  withEditing,
  withFilters,
  withHome,
  withNewNote,
  withNoteClosed,
  withNoteOpen,
  withPage,
  withSearch,
  withView,
} from "./appState";
import { type AppActions, AppStateContext, type AppStateValue } from "./AppStateContext";
import { currentSearch, pushSearch, subscribeToSearch } from "./urlStore";

const START_BACKEND = defaultBackend(window.location);

/** Apply a change to the state in the address as it is now, not as it was at the last render. */
function change(next: (state: AppState) => AppState): void {
  const state = parseState(currentSearch(), START_BACKEND);
  pushSearch(serializeState(next(state), START_BACKEND));
}

const actions: AppActions = {
  chooseBackend: (backend) => {
    change((state) => ({ ...state, backend }));
  },
  chooseUser: (user) => {
    change((state) => ({ ...state, user }));
  },
  show: (view) => {
    change((state) => withView(state, view));
  },
  filter: (filters) => {
    change((state) => withFilters(state, filters));
  },
  clearFilters: () => {
    change((state) => withFilters(state, NO_FILTERS));
  },
  openNote: (id) => {
    change((state) => withNoteOpen(state, id));
  },
  closeNote: () => {
    change(withNoteClosed);
  },
  newNote: () => {
    change(withNewNote);
  },
  edit: (editing) => {
    change((state) => withEditing(state, editing));
  },
  page: (pages) => {
    change((state) => withPage(state, pages));
  },
  search: (q) => {
    change((state) => withSearch(state, q));
  },
  searchWithin: (within) => {
    change((state) => ({ ...state, within }));
  },
  followTo: (depth) => {
    change((state) => ({ ...state, depth }));
  },
  home: () => {
    change(withHome);
  },
};

export function AppStateProvider({ children }: { children: ReactNode }) {
  const search = useSyncExternalStore(subscribeToSearch, currentSearch);
  const state = useMemo(() => parseState(search, START_BACKEND), [search]);
  const [draft, setDraft] = useState<string>(EXAMPLES[0]);
  const value = useMemo<AppStateValue>(() => ({ state, actions, draft, setDraft }), [state, draft]);
  return <AppStateContext value={value}>{children}</AppStateContext>;
}
