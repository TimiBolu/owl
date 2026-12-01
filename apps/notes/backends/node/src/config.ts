import { resolve } from "node:path";

export interface Config {
  /** Where this backend listens, on 127.0.0.1. */
  port: number;
  owlUrl: string;
  owlToken: string;
  /** The apps/notes folder: queries.oql, seed.json and the built page are read from it. */
  notesApp: string;
  backend: string;
  language: string;
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): Config {
  const port = Number(env["PORT"] || 8712);
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error(`PORT is not a port number: ${env["PORT"]}`);
  }
  return {
    port,
    owlUrl: env["OWL_URL"] || "http://127.0.0.1:7979",
    // A made-up value for an Owl server on your own machine.
    owlToken: env["OWL_TOKEN"] || "notes-dev-token",
    // This file is in src/ or dist/, three folders below apps/notes.
    notesApp: env["NOTES_APP"] || resolve(import.meta.dirname, "..", "..", ".."),
    backend: "node",
    language: `Node.js ${process.version}`,
  };
}
