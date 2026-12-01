import { describe, expect, it } from "vitest";
import { baseUrl, defaultBackend, isBackendName, servingBackend } from "./backends";
import { inAreas, keysFor, seedKey } from "./keys";

const at = (port: string, hostname = "127.0.0.1", protocol = "http:") => ({ protocol, hostname, port });

describe("backends", () => {
  it("starts on the backend that served the page", () => {
    expect(defaultBackend(at("8711"))).toBe("python");
    expect(defaultBackend(at("8712"))).toBe("node");
    expect(defaultBackend(at("8713"))).toBe("go");
    expect(defaultBackend(at("8714"))).toBe("rust");
  });

  it("starts on python when served from anywhere else", () => {
    expect(servingBackend(at("5173"))).toBeNull();
    expect(defaultBackend(at("5173"))).toBe("python");
    expect(defaultBackend(at(""))).toBe("python");
  });

  it("reaches the other backends on the host that served the page", () => {
    expect(baseUrl("rust", at("8711", "notes.local"))).toBe("http://notes.local:8714");
    expect(baseUrl("python", at("8713", "localhost"))).toBe("http://localhost:8711");
  });

  it("reaches them on this machine from a page they did not serve", () => {
    expect(baseUrl("node", at("5173", "localhost"))).toBe("http://127.0.0.1:8712");
  });

  it("knows a backend's name from other text", () => {
    expect(isBackendName("go")).toBe(true);
    expect(isBackendName("java")).toBe(false);
    expect(isBackendName(null)).toBe(false);
  });
});

describe("query keys", () => {
  const a = keysFor("http://127.0.0.1:8711", "ada");

  it("differ by backend and by user", () => {
    expect(a.notebooks()).not.toEqual(keysFor("http://127.0.0.1:8712", "ada").notebooks());
    expect(a.notebooks()).not.toEqual(keysFor("http://127.0.0.1:8711", "ben").notebooks());
  });

  it("put a note's graph under the note", () => {
    expect(a.graph("n01", 3).slice(0, a.note("n01").length)).toEqual(a.note("n01"));
  });

  it("are matched by area, for one backend and every user of it", () => {
    const notes = inAreas("http://127.0.0.1:8711", ["notes", "tags"]);
    expect(notes(a.note("n01"))).toBe(true);
    expect(notes(a.noteList({ notebook: null, tag: null, author: null, pinned: null }, 0, 6))).toBe(true);
    expect(notes(keysFor("http://127.0.0.1:8711", "ben").tags())).toBe(true);
    expect(notes(a.stats())).toBe(false);
    expect(notes(keysFor("http://127.0.0.1:8712", "ada").note("n01"))).toBe(false);
    expect(notes(seedKey("http://127.0.0.1:8711"))).toBe(false);
  });
});
