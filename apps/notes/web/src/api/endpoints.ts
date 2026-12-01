import type { Client } from "./client";
import type {
  ActivityEntry,
  Backup,
  Catalogue,
  CheckAnswer,
  ChecklistChange,
  ChecklistItem,
  ConsoleRow,
  Deleted,
  ExplainRow,
  GraphNode,
  Health,
  NamedQuery,
  NewLink,
  NewNote,
  NewNotebook,
  Note,
  NoteAnswer,
  NoteChange,
  NoteFilters,
  NotesPage,
  Notebook,
  Rows,
  SearchAnswer,
  SeedAnswer,
  Stats,
  TagChange,
  TagCount,
  User,
} from "./types";

const id = encodeURIComponent;

/** Every route of the backends, typed. See the route table in ../../../README.md. */
export function createApi(client: Client) {
  return {
    health: (signal?: AbortSignal) => client.get<Health>("/api/health", undefined, signal),
    seed: () => client.post<SeedAnswer>("/api/seed"),
    queries: (signal?: AbortSignal) => client.get<Rows<NamedQuery>>("/api/queries", undefined, signal),

    users: (signal?: AbortSignal) => client.get<Rows<User>>("/api/users", undefined, signal),
    tags: (signal?: AbortSignal) => client.get<Rows<TagCount>>("/api/tags", undefined, signal),
    notebooks: (signal?: AbortSignal) => client.get<Rows<Notebook>>("/api/notebooks", undefined, signal),
    addNotebook: (body: { name: string; parent: string | null }) =>
      client.post<{ row: NewNotebook }>("/api/notebooks", body),
    deleteNotebook: (notebook: string) => client.delete<Deleted>(`/api/notebooks/${id(notebook)}`),

    notes: (filters: NoteFilters, offset: number, limit: number, signal?: AbortSignal) =>
      client.get<NotesPage>("/api/notes", { ...filters, offset, limit }, signal),
    note: (note: string, signal?: AbortSignal) =>
      client.get<NoteAnswer>(`/api/notes/${id(note)}`, undefined, signal),
    graph: (note: string, depth: number, signal?: AbortSignal) =>
      client.get<Rows<GraphNode>>(`/api/notes/${id(note)}/graph`, { depth }, signal),
    addNote: (body: NewNote) => client.post<{ row: Note }>("/api/notes", body),
    changeNote: (note: string, body: NoteChange) => client.put<{ row: Note }>(`/api/notes/${id(note)}`, body),
    deleteNote: (note: string) => client.delete<Deleted>(`/api/notes/${id(note)}`),
    pin: (note: string) => client.post<{ row: { id: string; pinned: boolean } }>(`/api/notes/${id(note)}/pin`),
    changeTags: (note: string, body: TagChange) =>
      client.post<{ row: { id: string; tags: string[] } }>(`/api/notes/${id(note)}/tags`, body),
    changeChecklist: (note: string, body: ChecklistChange) =>
      client.post<{ row: { id: string; checklist: ChecklistItem[] } }>(`/api/notes/${id(note)}/checklist`, body),
    addLink: (body: NewLink) => client.post<{ row: { id: string } }>("/api/links", body),
    deleteLink: (link: string) => client.delete<Deleted>(`/api/links/${id(link)}`),

    search: (q: string, k: number, notebook: string | null, signal?: AbortSignal) =>
      client.get<SearchAnswer>("/api/search", { q, k, notebook }, signal),
    stats: (signal?: AbortSignal) => client.get<Stats>("/api/stats", undefined, signal),
    activity: (limit: number, signal?: AbortSignal) =>
      client.get<Rows<ActivityEntry>>("/api/activity", { limit }, signal),

    catalogue: (signal?: AbortSignal) => client.get<Catalogue>("/api/catalogue", undefined, signal),
    check: (query: string) => client.post<CheckAnswer>("/api/console/check", { query }),
    run: (query: string) => client.post<Rows<ConsoleRow>>("/api/console/run", { query }),
    explain: (query: string) => client.post<Rows<ExplainRow>>("/api/console/explain", { query }),
    backup: () => client.post<Backup>("/api/backup"),
  };
}

export type Api = ReturnType<typeof createApi>;
