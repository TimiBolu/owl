import type { AppState } from "./appState";
import { INSIGHTS } from "../features/insights/insights";

/**
 * The named queries (see queries.oql) behind what the state puts on
 * screen, for the foot of the page. The console has none: what is typed
 * there is sent as written.
 */
export function queriesBehind(state: AppState): string[] {
  switch (state.view) {
    case "notes":
      if (state.mode === "new") return ["note_insert", "activity_insert"];
      if (state.note !== null && state.mode === "edit") return ["note_text", "note_update"];
      if (state.note !== null) return ["notes_list", "notes_count", "note_get", "note_similar", "note_graph"];
      return ["notes_list", "notes_count", "notebooks", "tags", "users"];
    case "search":
      return [state.within && state.filters.notebook !== null ? "search_in_notebook" : "search_all", "search_words"];
    case "insights":
      return INSIGHTS.map((insight) => `stats_${insight.name}`);
    case "activity":
      return ["activity_feed"];
    case "console":
      return [];
    case "benchmarks":
      // Measured beforehand and read from a file: nothing is asked now.
      return [];
  }
}
