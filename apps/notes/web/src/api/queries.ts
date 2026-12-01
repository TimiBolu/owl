import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { useApi } from "./ApiContext";
import type { NoteFilters } from "./types";

/** Enough to offer every note as the target of a link. The backends give at most 100. */
const ALL_NOTES = 100;

export function useHealth() {
  const { api, keys, ready } = useApi();
  return useQuery({ queryKey: keys.health(), queryFn: ({ signal }) => api.health(signal), enabled: ready });
}

/** The app's named queries by name, for showing what a view asked. */
export function useNamedQueries() {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.queries(),
    queryFn: ({ signal }) => api.queries(signal),
    select: (answer) => new Map(answer.rows.map((row) => [row.name, row.query])),
    staleTime: Infinity,
    enabled: ready,
  });
}

export function useUsers() {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.users(),
    queryFn: ({ signal }) => api.users(signal),
    select: (answer) => answer.rows,
    enabled: ready,
  });
}

export function useTags() {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.tags(),
    queryFn: ({ signal }) => api.tags(signal),
    select: (answer) => answer.rows,
    enabled: ready,
  });
}

export function useNotebooks() {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.notebooks(),
    queryFn: ({ signal }) => api.notebooks(signal),
    select: (answer) => answer.rows,
    enabled: ready,
  });
}

export function useNotes(filters: NoteFilters, offset: number, limit: number) {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.noteList(filters, offset, limit),
    queryFn: ({ signal }) => api.notes(filters, offset, limit, signal),
    // The page being left stays on screen until the next one arrives.
    placeholderData: keepPreviousData,
    enabled: ready,
  });
}

export function useAllNotes() {
  return useNotes({ notebook: null, tag: null, author: null, pinned: null }, 0, ALL_NOTES);
}

export function useNote(id: string) {
  const { api, keys, ready } = useApi();
  return useQuery({ queryKey: keys.note(id), queryFn: ({ signal }) => api.note(id, signal), enabled: ready });
}

export function useGraph(id: string, depth: number) {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.graph(id, depth),
    queryFn: ({ signal }) => api.graph(id, depth, signal),
    select: (answer) => answer.rows,
    placeholderData: (previous, previousQuery) =>
      // Keep the list while the depth changes, but not across notes.
      previousQuery?.queryKey[5] === id ? previous : undefined,
    enabled: ready,
  });
}

export function useSearch(q: string, k: number, notebook: string | null) {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.search(q, k, notebook),
    queryFn: ({ signal }) => api.search(q, k, notebook, signal),
    placeholderData: keepPreviousData,
    enabled: ready && q !== "",
  });
}

export function useStats() {
  const { api, keys, ready } = useApi();
  return useQuery({ queryKey: keys.stats(), queryFn: ({ signal }) => api.stats(signal), enabled: ready });
}

export function useActivity(limit: number) {
  const { api, keys, ready } = useApi();
  return useQuery({
    queryKey: keys.activity(limit),
    queryFn: ({ signal }) => api.activity(limit, signal),
    select: (answer) => answer.rows,
    enabled: ready,
  });
}

export function useCatalogue() {
  const { api, keys, ready } = useApi();
  return useQuery({ queryKey: keys.catalogue(), queryFn: ({ signal }) => api.catalogue(signal), enabled: ready });
}
