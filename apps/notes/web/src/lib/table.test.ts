import { describe, expect, it } from "vitest";
import type { Notebook } from "../api/types";
import { commaList, lines } from "./format";
import { cellOf, cellText, columnsOf, heading, VALUE_COLUMN } from "./table";
import { notebookTree } from "./tree";

describe("columnsOf", () => {
  it("keeps the order the keys arrive in, and does not sort them", () => {
    const rows = JSON.parse('[{"title": "b", "words": 3, "author": "a"}, {"title": "c", "words": 1, "author": "z"}]') as unknown[];
    expect(columnsOf(rows)).toEqual(["title", "words", "author"]);
  });

  it("adds a key a later row brings, after those already seen", () => {
    expect(columnsOf([{ zeta: 1, alpha: 2 }, { alpha: 3, middle: 4, zeta: 5 }])).toEqual(["zeta", "alpha", "middle"]);
  });

  it("gives bare values one column", () => {
    expect(columnsOf([14])).toEqual([VALUE_COLUMN]);
    expect(columnsOf(["a", [1, 2], null])).toEqual([VALUE_COLUMN]);
    expect(columnsOf([{ n: 1 }, 2])).toEqual(["n", VALUE_COLUMN]);
  });

  it("has none for no rows", () => {
    expect(columnsOf([])).toEqual([]);
  });
});

describe("cells", () => {
  it("are read from a row by column, or are the row itself", () => {
    expect(cellOf({ n: 1 }, "n")).toBe(1);
    expect(cellOf({ n: 1 }, "m")).toBeUndefined();
    expect(cellOf(14, VALUE_COLUMN)).toBe(14);
    expect(cellOf(14, "n")).toBeUndefined();
  });

  it("are written as text", () => {
    expect(cellText(null)).toBe("");
    expect(cellText(undefined)).toBe("");
    expect(cellText(0)).toBe("0");
    expect(cellText(false)).toBe("false");
    expect(cellText("words")).toBe("words");
    expect(cellText(["a", "b"])).toBe('["a","b"]');
    expect(cellText({ done: true })).toBe('{"done":true}');
  });

  it("are headed by their names, with spaces", () => {
    expect(heading("nearest_elsewhere")).toBe("nearest elsewhere");
  });
});

describe("notebookTree", () => {
  const notebook = (id: string, parent: string | null): Notebook => ({
    id, name: id, parent, created: "", owner: "", notes: 0, below: 0, all_notes: 0,
  });

  it("puts each notebook under its parent, in the order they came", () => {
    const tree = notebookTree([notebook("meetings", "work"), notebook("owl", "projects"), notebook("projects", "work"), notebook("work", null)]);
    expect(tree.map((node) => node.notebook.id)).toEqual(["work"]);
    expect(tree[0]?.children.map((node) => node.notebook.id)).toEqual(["meetings", "projects"]);
    expect(tree[0]?.children[1]?.children.map((node) => node.notebook.id)).toEqual(["owl"]);
  });

  it("keeps at the top a notebook whose parent is missing", () => {
    expect(notebookTree([notebook("lost", "gone"), notebook("top", null)]).map((node) => node.notebook.id)).toEqual(["lost", "top"]);
  });
});

describe("text from a form", () => {
  it("is split into tags and checklist items", () => {
    expect(commaList(" a, b ,, c ")).toEqual(["a", "b", "c"]);
    expect(lines(" one \n\n two\n")).toEqual(["one", "two"]);
  });
});
