import { describe, expect, it } from "vitest";
import {
  type AppState,
  initialState,
  NO_FILTERS,
  PAGE_SIZE,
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
} from "./appState";
import { queriesBehind } from "./asked";

const start = initialState("python");

describe("parseState", () => {
  it("gives the defaults for an empty address", () => {
    expect(parseState("", "python")).toEqual(start);
    expect(parseState("", "rust").backend).toBe("rust");
  });

  it("reads everything an address can say", () => {
    const state = parseState(
      "?backend=go&user=ben&notebook=work&tag=planning&author=chi&pinned=true&offset=12&note=n05&mode=edit&depth=5",
      "python",
    );
    expect(state).toEqual<AppState>({
      backend: "go",
      user: "ben",
      view: "notes",
      filters: { notebook: "work", tag: "planning", author: "chi", pinned: true },
      offset: 12,
      note: "n05",
      mode: "edit",
      q: "",
      within: false,
      depth: 5,
    });
  });

  it("takes the default for what it does not understand", () => {
    const state = parseState("?backend=java&view=nowhere&offset=-3&depth=99&pinned=maybe&notebook=", "node");
    expect(state.backend).toBe("node");
    expect(state.view).toBe("notes");
    expect(state.offset).toBe(0);
    expect(state.depth).toBe(5);
    expect(state.filters).toEqual(NO_FILTERS);
  });

  it("does not edit without a note, or search without words", () => {
    expect(parseState("?mode=edit", "python").mode).toBe("read");
    expect(parseState("?view=search", "python").view).toBe("notes");
    expect(parseState("?view=search&q=owl", "python").view).toBe("search");
  });

  it("has no open note while a new one is written", () => {
    const state = parseState("?mode=new&note=n01", "python");
    expect(state.mode).toBe("new");
    expect(state.note).toBeNull();
  });
});

describe("serializeState", () => {
  it("leaves the defaults out", () => {
    expect(serializeState(start, "python")).toBe("");
    expect(serializeState(start, "go")).toBe("?backend=python");
  });

  it("comes back as it went, through an address", () => {
    const states: AppState[] = [
      start,
      { ...start, backend: "rust", user: "dee", view: "console" },
      withFilters(start, { notebook: "work", tag: "a tag & more", pinned: true }),
      withPage(withNoteOpen(start, "n03"), 2),
      withEditing(withNoteOpen(start, "n03"), true),
      withNewNote(start),
      { ...withSearch(withFilters(start, { notebook: "owl" }), "vector index"), within: true },
      { ...withNoteOpen(start, "n01"), depth: 1 },
    ];
    for (const state of states) {
      expect(parseState(serializeState(state, "python"), "python")).toEqual(state);
    }
  });
});

describe("transitions", () => {
  it("go back to the first page of the notes when a filter changes", () => {
    const state = withFilters({ ...start, view: "insights", offset: 12, filters: { ...NO_FILTERS, tag: "book" } }, { author: "ada" });
    expect(state.view).toBe("notes");
    expect(state.offset).toBe(0);
    expect(state.filters).toEqual({ notebook: null, tag: "book", author: "ada", pinned: null });
  });

  it("page by six and never before the first", () => {
    expect(withPage(start, 1).offset).toBe(PAGE_SIZE);
    expect(withPage(withPage(start, 1), -1).offset).toBe(0);
    expect(withPage(start, -1).offset).toBe(0);
  });

  it("open a note for reading, from any view, keeping the filters", () => {
    const from = withFilters({ ...start, view: "activity", mode: "new" }, { tag: "book" });
    const state = withNoteOpen({ ...from, view: "activity" }, "n07");
    expect(state).toMatchObject({ view: "notes", note: "n07", mode: "read", filters: { tag: "book" } });
    expect(withNoteClosed(state)).toMatchObject({ note: null, mode: "read" });
  });

  it("only edit a note that is open", () => {
    expect(withEditing(start, true).mode).toBe("read");
    expect(withEditing(withNoteOpen(start, "n01"), true).mode).toBe("edit");
    expect(withEditing(withEditing(withNoteOpen(start, "n01"), true), false).mode).toBe("read");
  });

  it("search for trimmed words across everything, and ignore none", () => {
    expect(withSearch({ ...start, within: true }, "  owl  ")).toMatchObject({ view: "search", q: "owl", within: false });
    expect(withSearch(start, "   ")).toBe(start);
  });

  it("go home with nothing chosen, on the same backend and user", () => {
    const busy: AppState = { ...withNoteOpen(withFilters(start, { tag: "book" }), "n01"), backend: "go", user: "ben", offset: 6 };
    expect(withHome(busy)).toEqual({ ...start, backend: "go", user: "ben", depth: busy.depth });
  });
});

describe("queriesBehind", () => {
  it("names the queries of each view", () => {
    expect(queriesBehind(start)).toEqual(["notes_list", "notes_count", "notebooks", "tags", "users"]);
    expect(queriesBehind(withNoteOpen(start, "n01"))).toContain("note_graph");
    expect(queriesBehind(withEditing(withNoteOpen(start, "n01"), true))).toEqual(["note_text", "note_update"]);
    expect(queriesBehind(withNewNote(start))).toEqual(["note_insert", "activity_insert"]);
    expect(queriesBehind({ ...start, view: "activity" })).toEqual(["activity_feed"]);
    expect(queriesBehind({ ...start, view: "console" })).toEqual([]);
  });

  it("names one stats query for each of the eleven insights", () => {
    const names = queriesBehind({ ...start, view: "insights" });
    expect(names).toHaveLength(11);
    expect(names.every((name) => name.startsWith("stats_"))).toBe(true);
  });

  it("names the notebook search only when searching inside a picked notebook", () => {
    const search = withSearch(start, "owl");
    expect(queriesBehind(search)).toEqual(["search_all", "search_words"]);
    expect(queriesBehind({ ...search, within: true })).toEqual(["search_all", "search_words"]);
    expect(queriesBehind({ ...search, within: true, filters: { ...NO_FILTERS, notebook: "owl" } })).toEqual([
      "search_in_notebook",
      "search_words",
    ]);
  });
});
