import { buildApp } from "./app.js";
import { loadConfig } from "./config.js";

const config = loadConfig();
const app = await buildApp(config);

await app.listen({ host: "127.0.0.1", port: config.port });
console.log(`notes (${config.backend}) on http://127.0.0.1:${config.port}, asking Owl at ${config.owlUrl}`);

for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.once(signal, () => {
    void app.close().then(() => process.exit(0));
  });
}
