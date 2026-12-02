// The engine, in a worker: a browser gives files that can be read and
// written without waiting only to a worker. The page sends what to run and
// is sent back what came of it.
import init, { Owl } from "./owl_wasm.js";

const FOLDER = "owl-playground";
// The pool begins with this many files and is given more while it has
// fewer than `SPARE` holding nothing. The engine takes one for each file
// it makes and cannot wait for one.
const FIRST = 32, SPARE = 12, MORE = 16;
// Nothing checkpoints of its own accord here, so the log is folded into
// the checkpoint after this many runs.
const CHECKPOINT_EVERY = 20;

let owl = null, folder = null, handles = [], kept = false, why = "", runs = 0;

async function open(from, to) {
  const opened = [];
  for (let number = from; number < to; number++) {
    const file = await folder.getFileHandle(`file-${number}`, { create: true });
    opened.push(await file.createSyncAccessHandle());
  }
  return opened;
}

function close() {
  if (owl) owl.free();
  owl = null;
  for (const handle of handles) {
    try { handle.close(); } catch {}
  }
  handles = [];
}

async function start() {
  close();
  kept = false;
  why = "";
  try {
    const root = await navigator.storage.getDirectory();
    folder = await root.getDirectoryHandle(FOLDER, { create: true });
    let there = 0;
    for await (const _name of folder.keys()) there++;
    handles = await open(0, Math.max(there, FIRST));
    owl = Owl.openKept(handles);
    kept = true;
  } catch (error) {
    // Another tab has the files, or this browser has no such file system:
    // the database is held in memory, and the page says so.
    close();
    why = /Access Handle/.test(String(error?.message)) ? "another tab" : "no files";
    owl = new Owl();
  }
}

async function topUp() {
  if (!kept || owl.freeSlots() >= SPARE) return;
  const more = await open(handles.length, handles.length + MORE);
  handles.push(...more);
  owl.addSlots(more);
}

function about() {
  const files = kept ? JSON.parse(owl.files()) : [];
  return {
    kept,
    why,
    files: files.length,
    bytes: files.reduce((total, file) => total + file.size, 0),
    // What is in the database now: its collections, their fields and how many rows each has.
    collections: JSON.parse(owl.describe()),
  };
}

// The engine is a large file, and it is fetched here, not by its loader,
// so that the page can be told how much of it has come: on a slow
// connection that is most of the wait. The page is told as well when the
// fetching stops short, which it could otherwise only take for the engine
// failing to start.
async function fetchEngine() {
  let got = 0, of = 0;
  try {
    // How many bytes the engine is. The response's own length is of the
    // file as it was packed to be sent, which is not what is counted here.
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
    await start();
  } catch (error) {
    self.postMessage({ stopped: { stage: "start", got: bytes.length, of: bytes.length, why: String(error?.message ?? error) } });
    throw error;
  }
});
// A request waits on this itself; without this line a failure would also
// be reported as one nothing was waiting for.
ready.catch(() => {});

self.onmessage = async ({ data: { id, kind, source } }) => {
  let answer;
  try {
    await ready;
    if (kind === "run") {
      const started = performance.now();
      const result = JSON.parse(owl.run(source));
      result.ms = performance.now() - started;
      if (kept && ++runs % CHECKPOINT_EVERY === 0) owl.checkpoint();
      await topUp();
      answer = { result, about: about() };
    } else if (kind === "forget") {
      // Start over: close the files and remove them, then begin again.
      close();
      if (folder) {
        const root = await navigator.storage.getDirectory();
        await root.removeEntry(FOLDER, { recursive: true }).catch(() => {});
      }
      await start();
      answer = { about: about() };
    } else {
      answer = { about: about() };
    }
  } catch (error) {
    answer = {
      result: { rows: [], columns: [], ran: 0, errors: [String(error?.message ?? error)], ms: 0 },
      about: owl ? about() : { kept: false, why: "no engine", files: 0, bytes: 0, collections: [] },
    };
  }
  self.postMessage({ id, ...answer });
};
