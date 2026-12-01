#!/usr/bin/env node
/**
 * Owlgen writes a TypeScript function for every named query in a file.
 *
 *     owlgen --queries queries.oql --out src/notesdb.ts
 *
 * It asks an Owl server that holds the schema what each query takes and
 * gives, and writes a function with typed parameters and typed rows. A
 * query the schema does not accept stops it, naming the query, so a field
 * renamed in the schema is found when the code is made and not when a
 * request runs. The server is read from --url and --token, or OWL_URL and
 * OWL_TOKEN.
 *
 * The queries stay in OQL, in the one file every language reads. Nothing
 * here builds a query.
 */
import { writeFileSync } from "node:fs";
import { parseArgs } from "node:util";

import { Client } from "./client.js";
import { generate } from "./generate.js";

async function run(): Promise<void> {
  const { values } = parseArgs({
    options: {
      queries: { type: "string", default: "queries.oql" },
      out: { type: "string", default: "queries_owl.ts" },
      url: { type: "string", default: process.env["OWL_URL"] ?? "" },
      token: { type: "string", default: process.env["OWL_TOKEN"] ?? "" },
    },
  });
  if (values.url === "") {
    throw new Error("no server: give --url or set OWL_URL to an Owl server that holds the schema");
  }
  const db = new Client(values.url, { token: values.token, timeoutMs: 60_000 });
  // Nothing is written unless every query was accepted.
  writeFileSync(values.out, await generate(db, values.queries));
}

run().catch((error: unknown) => {
  console.error(`owlgen: ${error instanceof Error ? error.message : String(error)}`);
  process.exit(1);
});
