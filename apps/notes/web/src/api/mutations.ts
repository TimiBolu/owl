import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useApi } from "./ApiContext";
import type { Api } from "./endpoints";
import { type Area, inAreas } from "./keys";
import type {
  CheckAnswer,
  ChecklistChange,
  ConsoleRow,
  ExplainRow,
  NewLink,
  NewNote,
  NoteChange,
  TagChange,
} from "./types";

/**
 * A change, and the areas of the data it makes stale. They are asked for
 * again for every user of this backend, and the change counts as under
 * way until they have answered, so a button stays disabled until the
 * page shows the result. A refusal is toasted by the query client.
 */
function useChange<Variables, Answer>(
  change: (api: Api, variables: Variables) => Promise<Answer>,
  stale: readonly Area[],
  before?: (variables: Variables) => void,
) {
  const { api, base } = useApi();
  const client = useQueryClient();
  return useMutation({
    mutationFn: (variables: Variables) => change(api, variables),
    onSuccess: (_answer, variables) => {
      before?.(variables);
      const touched = inAreas(base, stale);
      return client.invalidateQueries({ predicate: (query) => touched(query.queryKey) });
    },
  });
}

export function useAddNotebook() {
  return useChange(
    (api, body: { name: string; parent: string | null }) => api.addNotebook(body),
    ["notebooks", "users", "stats", "catalogue"],
  );
}

/**
 * Owl refuses this while notes or notebooks still refer to the notebook.
 * `onDeleted` runs before the list is asked for again: by the time the
 * new list arrives, the row that asked may no longer be on the page.
 */
export function useDeleteNotebook(onDeleted: (id: string) => void) {
  return useChange(
    (api, id: string) => api.deleteNotebook(id),
    ["notebooks", "users", "stats", "catalogue"],
    onDeleted,
  );
}

export function useAddNote() {
  return useChange(
    (api, body: NewNote) => api.addNote(body),
    ["notes", "notebooks", "tags", "users", "activity", "stats", "search", "catalogue"],
  );
}

export function useChangeNote(id: string) {
  return useChange(
    (api, body: NoteChange) => api.changeNote(id, body),
    ["notes", "notebooks", "activity", "stats", "search", "catalogue"],
  );
}

/**
 * `onDeleted` runs before anything is asked again, so the page can stop
 * showing the note first and never asks for one that is gone.
 */
export function useDeleteNote(onDeleted: (id: string) => void) {
  const { keys } = useApi();
  const client = useQueryClient();
  return useChange(
    (api, id: string) => api.deleteNote(id),
    ["notes", "notebooks", "tags", "users", "activity", "stats", "search", "catalogue"],
    (id) => {
      onDeleted(id);
      client.removeQueries({ queryKey: keys.note(id) });
    },
  );
}

export function usePin(id: string) {
  return useChange((api: Api) => api.pin(id), ["notes", "activity", "stats"]);
}

export function useChangeTags(id: string) {
  // The tags are part of a note's embedding, so search changes too.
  return useChange(
    (api, body: TagChange) => api.changeTags(id, body),
    ["notes", "tags", "users", "activity", "stats", "search", "catalogue"],
  );
}

export function useChangeChecklist(id: string) {
  return useChange(
    (api, body: ChecklistChange) => api.changeChecklist(id, body),
    ["notes", "activity", "stats", "catalogue"],
  );
}

export function useAddLink() {
  return useChange((api, body: NewLink) => api.addLink(body), ["notes", "activity", "catalogue"]);
}

export function useDeleteLink() {
  return useChange((api, id: string) => api.deleteLink(id), ["notes", "catalogue"]);
}

export function useBackup() {
  const { api } = useApi();
  return useMutation({ mutationFn: () => api.backup() });
}

export type ConsoleAsk = "check" | "run" | "explain";

export type ConsoleAnswer =
  | { ask: "check"; answer: CheckAnswer }
  | { ask: "run"; rows: ConsoleRow[] }
  | { ask: "explain"; rows: ExplainRow[] };

/** Check, run or explain what was typed. A refusal is shown by the console, not toasted. */
export function useConsole() {
  const { api } = useApi();
  return useMutation({
    mutationFn: async ({ ask, query }: { ask: ConsoleAsk; query: string }): Promise<ConsoleAnswer> => {
      if (ask === "check") return { ask, answer: await api.check(query) };
      if (ask === "run") return { ask, rows: (await api.run(query)).rows };
      return { ask, rows: (await api.explain(query)).rows };
    },
    meta: { showsOwnError: true },
  });
}
