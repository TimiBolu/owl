import type { StatName } from "../../api/types";

export interface Insight {
  /** The key in `GET /api/stats`, and the query `stats_<name>`. */
  name: StatName;
  title: string;
  /** Which part of Owl the query is there to show. */
  why: string;
  /** The columns, in the order to show them. */
  columns: readonly string[];
}

export const INSIGHTS: readonly Insight[] = [
  { name: "notebooks", title: "By notebook", why: "Groups through a reference, with a median.", columns: ["notebook", "notes", "words", "median"] },
  { name: "months", title: "Written by month", why: "Groups by month, with a running total.", columns: ["month", "n", "running"] },
  { name: "authors", title: "Authors, ranked", why: "Counts through a reverse relationship, then a rank.", columns: ["rank", "name", "notes", "words", "tags"] },
  { name: "longest", title: "Longest in each notebook", why: "The first row of each partition.", columns: ["notebook", "title", "words"] },
  { name: "themes", title: "Closest note from elsewhere", why: "The middle of a notebook's vectors, searched with.", columns: ["name", "nearest_elsewhere"] },
  { name: "shared_tags", title: "Notes that share a tag", why: "Every pair of notes, joined on a list.", columns: ["tag", "a", "b"] },
  { name: "todos", title: "Open items", why: "One row for every unticked item inside a note.", columns: ["title", "todo", "author"] },
  { name: "progress", title: "Checklist progress", why: "Groups over the items of every list.", columns: ["done", "n"] },
  { name: "attention", title: "Pinned or stale", why: "Two queries as one set, with a stored function.", columns: ["title", "pinned", "stale", "updated"] },
  { name: "sizes", title: "By length", why: "A group key worked out by cases.", columns: ["size", "n"] },
  { name: "owners", title: "Who owns what", why: "An optional capture: a user with no notebook still has a row.", columns: ["name", "notebook"] },
];
