// The engine for the lessons, in a worker of its own. It holds each lesson's database in memory
// only: a lesson starts from a database of its own making and leaves nothing behind, so it never
// touches the database /try keeps in the visitor's browser (worker.js).
import init, { Owl } from "./owl_wasm.js";

let owl = null;

// The engine is fetched here, not by its loader, so the page can be told how much has come.
async function fetchEngine() {
  let got = 0, of = 0;
  try {
    of = (await (await fetch(new URL("build.json", import.meta.url))).json()).bytes ?? 0;
  } catch {}
  try {
    const response = await fetch(new URL("owl_wasm_bg.wasm", import.meta.url));
    if (!response.ok) throw new Error(`the server answered ${response.status}`);
    const reader = response.body.getReader();
    const parts = [];
    let told = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      parts.push(value);
      got += value.length;
      if (performance.now() - told > 120) {
        told = performance.now();
        self.postMessage({ loading: { got, of: Math.max(of, got) } });
      }
    }
    self.postMessage({ loading: { got, of: got } });
    const bytes = new Uint8Array(got);
    let at = 0;
    for (const part of parts) {
      bytes.set(part, at);
      at += part.length;
    }
    return bytes;
  } catch (error) {
    self.postMessage({ stopped: { stage: "fetch", got, of, why: String(error?.message ?? error) } });
    throw error;
  }
}

const ready = fetchEngine().then(async (bytes) => {
  try {
    await init({ module_or_path: bytes });
    owl = new Owl();
    self.postMessage({ ready: true });
  } catch (error) {
    self.postMessage({ stopped: { stage: "start", got: bytes.length, of: bytes.length, why: String(error?.message ?? error) } });
    throw error;
  }
});
ready.catch(() => {});

function run(source) {
  const started = performance.now();
  const result = JSON.parse(owl.run(source));
  result.ms = performance.now() - started;
  return result;
}

self.onmessage = async ({ data: { id, kind, source } }) => {
  let result;
  try {
    await ready;
    if (kind === "reset") {
      // A new, empty database, then what the lesson starts from.
      owl.free();
      owl = new Owl();
    }
    result = run(source ?? "");
  } catch (error) {
    result = { rows: [], columns: [], ran: 0, errors: [String(error?.message ?? error)], ms: 0 };
  }
  self.postMessage({ id, result });
};
