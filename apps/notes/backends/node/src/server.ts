import { Client } from "owl-client";

import { buildApp } from "./app.js";
import { loadConfig } from "./config.js";
import { verify } from "./notesdb.js";

const config = loadConfig();
const app = await buildApp(config);

// Ask Owl whether the queries still fit its schema, and say so now if they
// do not: a field renamed in the schema is then read in this log, and not
// found by whoever makes the first request that needs it. The backend
// starts all the same, and without Owl there is no one to ask.
try {
  await verify(new Client(config.owlUrl, { token: config.owlToken, timeoutMs: 10_000 }));
} catch (error) {
  const reason = error instanceof Error ? error.message : String(error);
  console.error(`notes (${config.backend}): the queries were not checked against Owl's schema: ${reason}`);
}

await app.listen({ host: "127.0.0.1", port: config.port });
console.log(`notes (${config.backend}) on http://127.0.0.1:${config.port}, asking Owl at ${config.owlUrl}`);

for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.once(signal, () => {
    void app.close().then(() => process.exit(0));
  });
}
