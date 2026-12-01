import { createContext, use } from "react";
import type { NoteFilters } from "../api/types";
import type { BackendName } from "../api/backends";
import type { AppState, View } from "./appState";

export interface AppActions {
  chooseBackend: (backend: BackendName) => void;
  chooseUser: (user: string) => void;
  show: (view: View) => void;
  filter: (change: Partial<NoteFilters>) => void;
  clearFilters: () => void;
  openNote: (id: string) => void;
  closeNote: () => void;
  newNote: () => void;
  edit: (editing: boolean) => void;
  page: (pages: number) => void;
  search: (q: string) => void;
  searchWithin: (within: boolean) => void;
  followTo: (depth: number) => void;
  home: () => void;
}

export interface AppStateValue {
  state: AppState;
  actions: AppActions;
  /** The console's text, kept while other views are shown. */
  draft: string;
  setDraft: (text: string) => void;
}

export const AppStateContext = createContext<AppStateValue | null>(null);

export function useAppState(): AppStateValue {
  const value = use(AppStateContext);
  if (value === null) throw new Error("useAppState is used outside AppStateProvider");
  return value;
}
