// The shapes the backends answer with. They follow the reference backend
// (backends/python) and the selects in queries.oql.

export interface Health {
  backend: string;
  language: string;
  owl: { status: string; version: string };
}

export interface Rows<Row> {
  rows: Row[];
}

export interface User {
  id: string;
  name: string;
  email: string;
  joined: string;
  notes: number;
  notebooks: number;
}

export interface Notebook {
  id: string;
  name: string;
  parent: string | null;
  created: string;
  /** The owner's name, not their id. */
  owner: string;
  /** Notes in this notebook itself. */
  notes: number;
  /** Notebooks below this one, at any depth. */
  below: number;
  /** Notes here and in every notebook below. */
  all_notes: number;
}

export interface NewNotebook {
  id: string;
  name: string;
  parent: string | null;
  created: string;
}

export interface TagCount {
  tag: string;
  n: number;
}

export interface NoteSummary {
  id: string;
  title: string;
  pinned: boolean;
  tags: string[];
  words: number;
  created: string;
  updated: string;
  notebook: string;
  notebook_name: string;
  author: string;
  author_name: string;
  preview: string;
  stale: boolean;
  done: number;
  todo: number;
  links: number;
}

export interface NotesPage {
  rows: NoteSummary[];
  total: number;
  offset: number;
  limit: number;
}

export interface NoteFilters {
  notebook: string | null;
  tag: string | null;
  author: string | null;
  pinned: boolean | null;
}

export interface ChecklistItem {
  text: string;
  done: boolean;
}

export interface NoteLink {
  /** The link's own id. */
  id: string;
  kind: string;
  /** The note at the other end. */
  note: string;
  title: string;
}

export interface HistoryEntry {
  what: string;
  at: string;
  who: string;
}

export interface NotebookStep {
  id: string;
  name: string;
}

export interface Note {
  id: string;
  title: string;
  body: string;
  notebook: string;
  author: string;
  pinned: boolean;
  tags: string[];
  words: number;
  checklist: ChecklistItem[];
  created: string;
  updated: string;
  notebook_name: string;
  author_name: string;
  stale: boolean;
  has_vector: boolean;
  /** The notebooks above the note's own, nearest first. */
  path: NotebookStep[];
  links: NoteLink[];
  backlinks: NoteLink[];
  history: HistoryEntry[];
}

export interface SimilarNote {
  id: string;
  title: string;
  notebook: string;
  score: number;
}

export interface NoteAnswer {
  row: Note;
  similar: SimilarNote[];
}

export interface GraphNode {
  id: string;
  title: string;
  depth: number;
  notebook: string;
}

export interface NewNote {
  title: string;
  body: string;
  notebook: string;
  tags: string[];
  checklist: string[];
}

export interface NoteChange {
  title?: string;
  body?: string;
  notebook?: string;
}

export type TagChange = { add: string } | { remove: string };
/** `toggle` is the item's place in the list, counted from one. */
export type ChecklistChange = { add: string } | { toggle: number };

export interface NewLink {
  source: string;
  target: string;
  kind: string;
}

export interface Deleted {
  deleted: string;
}

export interface SearchHit {
  id: string;
  title: string;
  notebook: string;
  author: string;
  preview: string;
  /** Present on hits by meaning only. */
  score?: number;
}

export interface SearchAnswer {
  query: string;
  meaning: SearchHit[];
  words: SearchHit[];
}

export interface Stats {
  notebooks: { notebook: string; notes: number; words: number; median: number }[];
  months: { month: string; n: number; running: number }[];
  authors: { name: string; notes: number; words: number; tags: number; rank: number }[];
  longest: { id: string; title: string; notebook: string; words: number; place: number }[];
  shared_tags: { tag: string; a: string; b: string }[];
  themes: { name: string; nearest_elsewhere: string | null }[];
  todos: { note: string; title: string; todo: string; author: string }[];
  progress: { done: boolean; n: number }[];
  attention: { id: string; title: string; pinned: boolean; stale: boolean; updated: string }[];
  sizes: { size: string; n: number }[];
  owners: { name: string; notebook: string | null }[];
}

export type StatName = keyof Stats;

export interface ActivityEntry {
  id: string;
  what: string;
  at: string;
  who: string;
  /** Null once the note has been deleted. */
  note: string | null;
  title: string | null;
}

export interface CatalogueField {
  name: string;
  type: string;
  refers_to?: string;
}

export interface CatalogueRelationship {
  name: string;
  from: string;
  by: string;
}

export interface CatalogueIndex {
  kind: string;
  fields: string[];
  name?: string;
}

export interface CatalogueCollection {
  name: string;
  rows: number;
  fields: CatalogueField[];
  relationships: CatalogueRelationship[];
  indexes: CatalogueIndex[];
}

export interface Catalogue {
  collections: CatalogueCollection[];
  functions: { name: string; signature: string }[];
  builtin: string[];
  text: string;
}

/** What Owl says is wrong with a query. */
export interface Problem {
  code?: string;
  message: string;
  line?: number;
  column?: number;
  suggestion?: string;
  names?: Record<string, string[]>;
}

export type CheckAnswer =
  | { ok: true; collection: string; writes: boolean; parameters: string[] }
  | { ok: false; problem: Problem };

/** A console row is whatever the query selected, fields in the order asked. */
export type ConsoleRow = unknown;

export interface ExplainRow {
  path?: string;
  uses_index?: boolean;
  plan?: string;
}

export interface Backup {
  name: string;
  bytes: number;
  files: number;
  committed_lsn: number;
}

export interface SeedAnswer {
  seeded: boolean;
  inserted?: Record<string, number>;
}

export interface NamedQuery {
  name: string;
  query: string;
}

/** The body of every refusal: `{"error": {...}}`. */
export interface ErrorBody {
  error?: { code?: string; message?: string; problem?: Problem };
}
