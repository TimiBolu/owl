// The notes backend in Node.js. Built-in modules only.
//
// It keeps nothing itself: every request becomes one or more of the named
// queries in ../../queries.oql, sent to an Owl server over HTTP with their
// values as parameters. See ../../README.md for the routes, which are the
// same in all four backends.

import { createServer } from "node:http";
import { readFileSync, existsSync, statSync } from "node:fs";
import { dirname, join, resolve, extname, sep } from "node:path";
import { fileURLToPath } from "node:url";

const APP = process.env.NOTES_APP || resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
const OWL = process.env.OWL_URL || "http://127.0.0.1:7979";
const TOKEN = process.env.OWL_TOKEN || "notes-dev-token";
const PORT = Number(process.env.PORT || 8712);
const BACKEND = "node";
const LANGUAGE = "Node.js " + process.version;

const TYPES = { ".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8", ".css": "text/css; charset=utf-8" };

class ApiError extends Error {
  constructor(status, code, message, problem) {
    super(message);
    Object.assign(this, { status, code, problem });
  }
  body() {
    const error = { code: this.code, message: this.message };
    if (this.problem !== undefined && this.problem !== null) error.problem = this.problem;
    return { error };
  }
}

/** The queries by name: each runs from its `-- name:` line to the next. */
function loadQueries(path) {
  const queries = {};
  let name = null;
  let lines = [];
  for (const line of readFileSync(path, "utf8").split("\n")) {
    if (line.startsWith("-- name:")) {
      if (name) queries[name] = lines.join("\n").trim();
      name = line.slice("-- name:".length).trim();
      lines = [];
    } else if (name && !line.startsWith("--")) {
      lines.push(line);
    }
  }
  if (name) queries[name] = lines.join("\n").trim();
  return queries;
}

const QUERIES = loadQueries(join(APP, "queries.oql"));

// ---------------------------------------------------------------- embedding

const STOP = new Set("the and of to in is it for on with a an that this are be as at by or so then into after how what does who".split(" "));

/** Only the 26 letters are lowered, so that every language does the same. */
const lowerAscii = (text) => text.replace(/[A-Z]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 32));

/**
 * A note's text as a vector of 64 numbers, the same in every backend.
 *
 * Owl stores and searches vectors and does not make them. A real app would
 * ask an embedding model; this stands in for one with nothing to install:
 * each word adds one, signed, at a place chosen by its hash.
 */
function embed(text) {
  const vector = new Array(64).fill(0);
  for (const token of lowerAscii(text).match(/[a-z0-9]+/g) || []) {
    if (token.length < 2 || STOP.has(token)) continue;
    let h = 2166136261;
    for (let i = 0; i < token.length; i++) {
      // Math.imul keeps the product to 32 bits, as the other languages do.
      h = Math.imul(h ^ token.charCodeAt(i), 16777619) >>> 0;
    }
    vector[h % 64] += (h & 0x80000000) === 0 ? 1 : -1;
  }
  const length = Math.sqrt(vector.reduce((sum, x) => sum + x * x, 0));
  if (length === 0) return null;
  return vector.map((x) => Math.round((x / length) * 1e6) / 1e6);
}

const noteVector = (title, body, tags) => embed([title, body, tags.join(" ")].join(" "));

const countWords = (text) => text.split(/\s+/).filter(Boolean).length;

function newId(prefix) {
  const digits = "0123456789abcdefghijklmnopqrstuvwxyz";
  let random = "";
  for (let i = 0; i < 4; i++) random += digits[Math.floor(Math.random() * 36)];
  return prefix + Date.now().toString(36) + random;
}

// ---------------------------------------------------------------------- owl

/** One request to Owl. Gives the status and the JSON it answered with. */
async function owl(method, path, body) {
  let response;
  try {
    response = await fetch(OWL + path, {
      method,
      headers: { Authorization: "Bearer " + TOKEN, ...(body === undefined ? {} : { "Content-Type": "application/json" }) },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch (error) {
    throw new ApiError(502, "owl_unreachable", `the Owl server at ${OWL} did not answer: ${error.cause?.message || error.message}`);
  }
  const text = await response.text();
  try {
    return [response.status, text ? JSON.parse(text) : null];
  } catch {
    return [response.status, { error: { code: "owl_error", message: text } }];
  }
}

function failure(status, answer) {
  const error = (answer && answer.error) || {};
  return new ApiError(status, error.code || "owl_error", error.message || "Owl refused the request", error.problem);
}

/** Run a named query with its parameters, and give its rows. */
async function run(name, params = {}, transaction, more = {}) {
  const body = { query: QUERIES[name], params, ...more };
  if (transaction !== undefined && transaction !== null) body.transaction = transaction;
  const [status, answer] = await owl("POST", "/v1/query", body);
  if (status !== 200) throw failure(status, answer);
  return answer.rows;
}

/**
 * Do `work` in one transaction. A commit refused because someone else
 * changed the same row is the whole of the work done again, up to three
 * times.
 */
async function transact(work) {
  for (let attempt = 0; attempt < 3; attempt++) {
    let [status, answer] = await owl("POST", "/v1/transactions", {});
    if (status !== 200) throw failure(status, answer);
    const tx = answer.transaction;
    let result;
    try {
      result = await work(tx);
    } catch (error) {
      await owl("POST", `/v1/transactions/${tx}/rollback`, {});
      throw error;
    }
    [status, answer] = await owl("POST", `/v1/transactions/${tx}/commit`, {});
    if (status === 200) return result;
    if (status !== 409 || attempt === 2) throw failure(status, answer);
  }
  throw new ApiError(409, "conflict", "the note kept changing under this request");
}

const record = (tx, who, what, note) => run("activity_insert", { id: newId("a"), note, who, what }, tx);
const missing = (what, id) => new ApiError(404, "not_found", `no ${what} has the id ${id}`);
const invalid = (message) => new ApiError(400, "invalid_request", message);
const textOf = (value) => (typeof value === "string" ? value.trim() : "");

function whole(value, fallback, least, most) {
  let number;
  if (typeof value === "number" && Number.isFinite(value)) number = Math.trunc(value);
  else if (typeof value === "string" && /^\s*[+-]?\d+\s*$/.test(value)) number = parseInt(value, 10);
  else return fallback;
  return Math.max(least, Math.min(most, number));
}

async function noteRow(id) {
  const rows = await run("note_get", { id });
  if (!rows.length) throw missing("note", id);
  return rows[0];
}

// ----------------------------------------------------------------- handlers

async function getHealth() {
  const [, answer] = await owl("GET", "/v1/health");
  return [200, { backend: BACKEND, language: LANGUAGE, owl: answer }];
}

const getUsers = async () => [200, { rows: await run("users") }];
const getNotebooks = async () => [200, { rows: await run("notebooks") }];

async function postNotebook(req) {
  const name = textOf(req.body.name);
  if (!name) throw invalid("a notebook needs a name");
  const rows = await run("notebook_insert", { id: newId("nb"), name, owner: req.user, parent: req.body.parent ?? null });
  return [201, { row: rows[0] }];
}

async function deleteNotebook(req, id) {
  if (!(await run("notebook_delete", { id })).length) throw missing("notebook", id);
  return [200, { deleted: id }];
}

function listFilters(req) {
  const pinned = req.query.pinned;
  return {
    notebook: req.query.notebook || null,
    tag: req.query.tag || null,
    author: req.query.author || null,
    pinned: pinned === undefined || pinned === "" ? null : pinned === "true",
  };
}

async function getNotes(req) {
  const filters = listFilters(req);
  const offset = whole(req.query.offset, 0, 0, 100000);
  const limit = whole(req.query.limit, 20, 1, 100);
  const rows = await run("notes_list", { ...filters, offset, limit });
  const total = (await run("notes_count", filters))[0].count;
  return [200, { rows, total, offset, limit }];
}

async function postNote(req) {
  const title = textOf(req.body.title);
  const body = textOf(req.body.body);
  const notebook = textOf(req.body.notebook);
  if (!title) throw invalid("a note needs a title");
  if (!notebook) throw invalid("a note needs a notebook");
  const tags = (req.body.tags || []).map(textOf).filter(Boolean);
  const checklist = (req.body.checklist || []).map(textOf).filter(Boolean).map((text) => ({ text, done: false }));
  const id = newId("n");
  await transact(async (tx) => {
    await run("note_insert", {
      id, title, body, notebook, author: req.user, tags,
      words: countWords(body), checklist, embedding: noteVector(title, body, tags),
    }, tx);
    await record(tx, req.user, "created", id);
  });
  return [201, { row: await noteRow(id) }];
}

async function getNote(req, id) {
  const row = await noteRow(id);
  // A note with no words to speak of has no vector, and nothing is like it.
  const similar = row.has_vector ? await run("note_similar", { id, k: 4 }) : [];
  return [200, { row, similar: similar.length ? similar[0].similar : [] }];
}

async function putNote(req, id) {
  const { title, body, notebook } = req.body;
  if (title !== undefined && title !== null && !textOf(title)) throw invalid("a note needs a title");
  await transact(async (tx) => {
    const rows = await run("note_text", { id }, tx);
    if (!rows.length) throw missing("note", id);
    const now = rows[0];
    const newTitle = title === undefined || title === null ? now.title : textOf(title);
    const newBody = body === undefined || body === null ? now.body : textOf(body);
    await run("note_update", {
      id, title: newTitle, body: newBody, notebook: notebook || null,
      words: countWords(newBody), embedding: noteVector(newTitle, newBody, now.tags),
    }, tx);
    await record(tx, req.user, "edited", id);
  });
  return [200, { row: await noteRow(id) }];
}

async function deleteNote(req, id) {
  await transact(async (tx) => {
    const rows = await run("note_delete", { id }, tx);
    if (!rows.length) throw missing("note", id);
    await record(tx, req.user, "deleted " + rows[0].title, null);
  });
  return [200, { deleted: id }];
}

async function postPin(req, id) {
  const row = await transact(async (tx) => {
    const rows = await run("note_pin", { id }, tx);
    if (!rows.length) throw missing("note", id);
    await record(tx, req.user, rows[0].pinned ? "pinned" : "unpinned", id);
    return rows[0];
  });
  return [200, { row }];
}

async function postTags(req, id) {
  const add = textOf(req.body.add);
  const remove = textOf(req.body.remove);
  if (Boolean(add) === Boolean(remove)) throw invalid("give a tag to add or a tag to remove");
  const row = await transact(async (tx) => {
    const rows = await run(add ? "tag_add" : "tag_remove", { id, tag: add || remove }, tx);
    if (!rows.length) throw missing("note", id);
    // The tags are part of what a note is about.
    const now = (await run("note_text", { id }, tx))[0];
    await run("note_embedding", { id, embedding: noteVector(now.title, now.body, now.tags) }, tx);
    await record(tx, req.user, add ? "tagged " + add : "untagged " + remove, id);
    return rows[0];
  });
  return [200, { row }];
}

async function postChecklist(req, id) {
  const add = textOf(req.body.add);
  const toggle = req.body.toggle;
  if (Boolean(add) === (toggle !== undefined && toggle !== null)) throw invalid("give an item to add or the place of one to toggle");
  const row = await transact(async (tx) => {
    const rows = add
      ? await run("checklist_add", { id, text: add }, tx)
      : await run("checklist_toggle", { id, place: whole(toggle, 0, 1, 10000) }, tx);
    if (!rows.length) throw missing("note", id);
    await record(tx, req.user, add ? "added an item" : "ticked an item", id);
    return rows[0];
  });
  return [200, { row }];
}

async function getGraph(req, id) {
  await noteRow(id);
  return [200, { rows: await run("note_graph", { id, depth: whole(req.query.depth, 3, 1, 10) }) }];
}

async function postLink(req) {
  const source = textOf(req.body.source);
  const target = textOf(req.body.target);
  const kind = textOf(req.body.kind) || "see also";
  if (!source || !target || source === target) throw invalid("a link runs from one note to another");
  const id = newId("l");
  await transact(async (tx) => {
    await run("link_insert", { id, source, target, kind }, tx);
    await record(tx, req.user, "linked to " + target, source);
  });
  return [201, { row: { id } }];
}

async function deleteLink(req, id) {
  if (!(await run("link_delete", { id })).length) throw missing("link", id);
  return [200, { deleted: id }];
}

async function getSearch(req) {
  const q = textOf(req.query.q);
  if (!q) throw invalid("say what to search for");
  const k = whole(req.query.k, 5, 1, 50);
  const notebook = req.query.notebook || null;
  const vector = embed(q);
  let meaning = [];
  if (vector !== null) {
    meaning = notebook
      ? await run("search_in_notebook", { q: vector, k, notebook })
      : await run("search_all", { q: vector, k });
  }
  const words = await run("search_words", { pattern: "%" + q + "%", k });
  return [200, { query: q, meaning, words }];
}

const getTags = async () => [200, { rows: await run("tags") }];

const STATS = ["notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"];

async function getStats() {
  const stats = {};
  for (const name of STATS) stats[name] = await run("stats_" + name);
  return [200, stats];
}

const getActivity = async (req) => [200, { rows: await run("activity_feed", { limit: whole(req.query.limit, 20, 1, 200) }) }];

async function passOn(method, path, body) {
  const [status, answer] = await owl(method, path, body);
  if (status !== 200) throw failure(status, answer);
  return [200, answer];
}

const getCatalogue = () => passOn("GET", "/v1/catalogue");

function consoleText(req) {
  const query = textOf(req.body.query);
  if (!query) throw invalid("write a query");
  return query;
}

const postCheck = (req) => passOn("POST", "/v1/check", { query: consoleText(req) });

// What a person types is only ever read, and only for so long.
async function consoleRun(query) {
  const [status, answer] = await owl("POST", "/v1/query", { query, read_only: true, max_ms: 2000, max_rows: 5000 });
  if (status !== 200) throw failure(status, answer);
  return [200, { rows: answer.rows }];
}

const postRun = (req) => consoleRun(consoleText(req));
const postExplain = (req) => consoleRun(consoleText(req).trimEnd().replace(/;+$/, "") + "\n.explain()");
const postBackup = () => passOn("POST", "/v1/backups", {});

async function postSeed() {
  if ((await run("seeded"))[0].count > 0) return [200, { seeded: false }];
  const seed = JSON.parse(readFileSync(join(APP, "seed.json"), "utf8"));
  for (const note of seed.notes) {
    note.words = countWords(note.body);
    note.embedding = noteVector(note.title, note.body, note.tags);
  }
  const inserted = {};
  for (const collection of ["users", "notebooks", "notes", "links"]) {
    const [status, answer] = await owl("POST", "/v1/insert", { collection, documents: seed[collection] });
    if (status !== 200) throw failure(status, answer);
    inserted[collection] = answer.inserted;
  }
  return [200, { seeded: true, inserted }];
}

// The app's own queries, so the page can show what it asked.
const getQueries = async () => [200, { rows: Object.keys(QUERIES).sort().map((name) => ({ name, query: QUERIES[name] })) }];

const getEmbed = async (req) => [200, { vector: embed(textOf(req.query.text)) }];

// A route is a method, the parts of its path, and what answers it. A part
// that begins with a colon stands for an id.
const ROUTES = [
  ["GET", "/api/health", getHealth],
  ["GET", "/api/users", getUsers],
  ["GET", "/api/notebooks", getNotebooks],
  ["POST", "/api/notebooks", postNotebook],
  ["DELETE", "/api/notebooks/:id", deleteNotebook],
  ["GET", "/api/notes", getNotes],
  ["POST", "/api/notes", postNote],
  ["GET", "/api/notes/:id", getNote],
  ["PUT", "/api/notes/:id", putNote],
  ["DELETE", "/api/notes/:id", deleteNote],
  ["POST", "/api/notes/:id/pin", postPin],
  ["POST", "/api/notes/:id/tags", postTags],
  ["POST", "/api/notes/:id/checklist", postChecklist],
  ["GET", "/api/notes/:id/graph", getGraph],
  ["POST", "/api/links", postLink],
  ["DELETE", "/api/links/:id", deleteLink],
  ["GET", "/api/search", getSearch],
  ["GET", "/api/tags", getTags],
  ["GET", "/api/stats", getStats],
  ["GET", "/api/activity", getActivity],
  ["GET", "/api/catalogue", getCatalogue],
  ["POST", "/api/console/check", postCheck],
  ["POST", "/api/console/run", postRun],
  ["POST", "/api/console/explain", postExplain],
  ["POST", "/api/backup", postBackup],
  ["POST", "/api/seed", postSeed],
  ["GET", "/api/queries", getQueries],
  ["GET", "/api/embed", getEmbed],
];

function findRoute(method, path) {
  const parts = path.replace(/^\/+|\/+$/g, "").split("/");
  for (const [routeMethod, pattern, handler] of ROUTES) {
    const wanted = pattern.replace(/^\/+|\/+$/g, "").split("/");
    if (routeMethod !== method || wanted.length !== parts.length) continue;
    const ids = [];
    let matches = true;
    for (let i = 0; i < wanted.length; i++) {
      if (wanted[i].startsWith(":")) ids.push(decodeURIComponent(parts[i]));
      else if (wanted[i] !== parts[i]) {
        matches = false;
        break;
      }
    }
    if (matches) return [handler, ids];
  }
  return [null, []];
}

const CORS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, PUT, DELETE, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type, X-User",
};

function sendJson(response, status, body) {
  const data = Buffer.from(JSON.stringify(body));
  response.writeHead(status, { "Content-Type": "application/json", "Content-Length": data.length, ...CORS });
  response.end(data);
}

const nothingAt = (what) => ({ error: { code: "not_found", message: "there is nothing at " + what } });

function serveFile(response, path) {
  const web = resolve(APP, "web");
  const file = resolve(web, path === "" || path === "/" ? "index.html" : path.replace(/^\/+/, ""));
  if (!file.startsWith(web + sep) || !existsSync(file) || !statSync(file).isFile()) {
    return sendJson(response, 404, nothingAt(path));
  }
  const data = readFileSync(file);
  response.writeHead(200, {
    "Content-Type": TYPES[extname(file)] || "application/octet-stream",
    "Content-Length": data.length,
    "Cache-Control": "no-store",
  });
  response.end(data);
}

async function answer(request, response) {
  const url = new URL(request.url, "http://localhost");
  const method = request.method;
  if (method === "OPTIONS") {
    response.writeHead(204, { ...CORS, "Content-Length": 0 });
    return response.end();
  }
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  const raw = Buffer.concat(chunks).toString("utf8");
  if (!url.pathname.startsWith("/api/")) {
    return method === "GET" ? serveFile(response, url.pathname) : sendJson(response, 404, nothingAt(url.pathname));
  }
  const [handler, ids] = findRoute(method, url.pathname);
  if (!handler) return sendJson(response, 404, nothingAt(method + " " + url.pathname));
  const req = { query: Object.fromEntries(url.searchParams), user: request.headers["x-user"] || "ada", body: {} };
  try {
    req.body = raw ? JSON.parse(raw) : {};
    if (req.body === null || typeof req.body !== "object" || Array.isArray(req.body)) throw new Error("not an object");
  } catch {
    return sendJson(response, 400, { error: { code: "invalid_request", message: "the body is not a JSON object" } });
  }
  try {
    const [status, body] = await handler(req, ...ids);
    sendJson(response, status, body);
  } catch (error) {
    if (error instanceof ApiError) return sendJson(response, error.status, error.body());
    sendJson(response, 500, { error: { code: "internal", message: String(error && error.message) } });
  }
}

createServer((request, response) => {
  answer(request, response).catch((error) => sendJson(response, 500, { error: { code: "internal", message: String(error) } }));
}).listen(PORT, "127.0.0.1", () => {
  console.log(`notes (${BACKEND}) on http://127.0.0.1:${PORT}, asking Owl at ${OWL}`);
});
