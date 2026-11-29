// The notes app's one page. No build step and nothing to install: it asks
// whichever backend is chosen, and all four answer alike.

const BACKENDS = [
  { name: "python", port: 8711 },
  { name: "node", port: 8712 },
  { name: "go", port: 8713 },
  { name: "rust", port: 8714 },
];
const PAGE = 6;

const here = BACKENDS.find((b) => String(b.port) === location.port);
const state = {
  base: here ? location.origin : "http://127.0.0.1:8711",
  user: "ada",
  view: "notes",
  filters: { notebook: null, tag: null, author: null, pinned: null },
  offset: 0,
  note: null,
  mode: "read",
  search: null,
  users: [],
  notebooks: [],
  queries: {},
  asked: [],
  console: "notes.where { .words > 25 }.sort { .words desc }.select { title, words, author: .author.name }",
};

// ------------------------------------------------------------------- helpers

/** An element, its attributes and what is inside it. Text is never markup. */
function h(tag, attributes, ...children) {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes || {})) {
    if (value === null || value === undefined || value === false) continue;
    if (name.startsWith("on")) element.addEventListener(name.slice(2), value);
    else if (name === "class") element.className = value;
    else if (name in element && name !== "list") element[name] = value;
    else element.setAttribute(name, value);
  }
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined || child === false) continue;
    element.append(child instanceof Node ? child : String(child));
  }
  return element;
}

const $ = (id) => document.getElementById(id);

function toast(message) {
  const box = $("toast");
  box.textContent = message;
  box.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (box.hidden = true), 6000);
}

/** One request to the chosen backend. A refusal is thrown with its message. */
async function api(method, path, body) {
  const started = performance.now();
  let response;
  try {
    response = await fetch(state.base + path, {
      method,
      headers: { "X-User": state.user, ...(body === undefined ? {} : { "Content-Type": "application/json" }) },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    throw new Error(`The ${backendName()} backend at ${state.base} is not answering.`);
  }
  const answer = await response.json();
  const took = Math.round(performance.now() - started);
  $("status").textContent = `${method} ${path.split("?")[0]} answered by the ${backendName()} backend in ${took} ms`;
  if (!response.ok) {
    const error = new Error(answer.error ? answer.error.message : "The request was refused.");
    error.code = answer.error && answer.error.code;
    error.problem = answer.error && answer.error.problem;
    throw error;
  }
  return answer;
}

/** Do something that may be refused, and say so if it is. */
async function attempt(work) {
  try {
    return await work();
  } catch (error) {
    toast(error.message);
    return undefined;
  }
}

const backendName = () => (BACKENDS.find((b) => state.base.endsWith(":" + b.port)) || { name: "chosen" }).name;
const when = (text) => (text ? new Date(text).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" }) : "");
const day = (text) => (text ? new Date(text).toLocaleDateString(undefined, { dateStyle: "medium" }) : "");
const query = (values) => {
  const params = new URLSearchParams();
  for (const [name, value] of Object.entries(values)) if (value !== null && value !== undefined && value !== "") params.set(name, value);
  const text = params.toString();
  return text ? "?" + text : "";
};

/** Note the named queries a view is drawn from, for the foot of the page. */
function asks(...names) {
  state.asked = names;
  const list = $("asked-list");
  list.replaceChildren(
    ...names.flatMap((name) => [h("h4", {}, name), h("pre", {}, state.queries[name] || "(sent as written)")]),
  );
}

function table(rows, columns) {
  if (!rows || !rows.length) return h("p", { class: "muted small" }, "No rows.");
  const names = columns || [...new Set(rows.flatMap((row) => (row && typeof row === "object" ? Object.keys(row) : ["value"])))];
  const cell = (value) => (value === null || value === undefined ? "" : typeof value === "object" ? JSON.stringify(value) : String(value));
  return h("div", { class: "scroll" },
    h("table", {},
      h("thead", {}, h("tr", {}, names.map((name) => h("th", {}, name.replaceAll("_", " "))))),
      h("tbody", {}, rows.map((row) =>
        h("tr", {}, names.map((name) => {
          const value = row && typeof row === "object" ? row[name] : row;
          return h("td", { class: typeof value === "number" ? "num" : null }, cell(value));
        })),
      )),
    ),
  );
}

const noteLink = (id, title) => h("button", { class: "link", onclick: () => openNote(id) }, title || id);

// ------------------------------------------------------------------- sidebar

async function loadSide() {
  const [notebooks, tags, users] = await Promise.all([api("GET", "/api/notebooks"), api("GET", "/api/tags"), api("GET", "/api/users")]);
  state.notebooks = notebooks.rows;
  state.users = users.rows;
  const userBox = $("user");
  userBox.replaceChildren(...users.rows.map((u) => h("option", { value: u.id, selected: u.id === state.user }, u.name)));

  const view = (name, label) =>
    h("li", {}, h("button", { class: "pick" + (state.view === name ? " on" : ""), onclick: () => show(name) }, label));
  const children = (parent) =>
    notebooks.rows.filter((n) => (n.parent || null) === parent).map((n) =>
      h("li", {},
        h("div", { class: "row" },
          h("button", {
            class: "pick" + (state.filters.notebook === n.id && state.view === "notes" ? " on" : ""),
            title: `${n.notes} here, ${n.all_notes} with the ${n.below} below. Owner: ${n.owner}`,
            onclick: () => filter({ notebook: state.filters.notebook === n.id ? null : n.id }),
          }, h("span", {}, n.name), h("small", {}, n.all_notes)),
          h("button", { class: "quiet", title: `Delete ${n.name}`, "aria-label": `Delete ${n.name}`, onclick: () => removeNotebook(n) }, "×"),
        ),
        h("ul", {}, children(n.id)),
      ),
    );
  const picked = state.notebooks.find((n) => n.id === state.filters.notebook);
  $("side").replaceChildren(
    h("h2", {}, "Views"),
    h("ul", {}, view("notes", "Notes"), view("insights", "Insights"), view("activity", "Activity"), view("console", "Console")),
    h("h2", {}, "Notebooks"),
    h("ul", {}, children(null)),
    h("form", { class: "inline", onsubmit: addNotebook },
      h("input", { name: "name", placeholder: picked ? `New, under ${picked.name}` : "New notebook", "aria-label": "New notebook name" }),
      h("button", {}, "Add"),
    ),
    h("h2", {}, "Tags"),
    h("div", {}, tags.rows.map((t) =>
      h("button", {
        class: "tag", "aria-pressed": String(state.filters.tag === t.tag),
        style: state.filters.tag === t.tag ? "outline: 2px solid var(--accent)" : null,
        onclick: () => filter({ tag: state.filters.tag === t.tag ? null : t.tag }),
      }, t.tag, " ", h("span", { class: "count" }, t.n)),
    )),
  );
}

async function addNotebook(event) {
  event.preventDefault();
  const name = event.target.elements.name.value;
  const made = await attempt(() => api("POST", "/api/notebooks", { name, parent: state.filters.notebook }));
  if (made) await loadSide();
}

async function removeNotebook(notebook) {
  // Owl refuses this while notes or notebooks still refer to it; the
  // refusal is shown as it came.
  const gone = await attempt(() => api("DELETE", "/api/notebooks/" + notebook.id));
  if (!gone) return;
  if (state.filters.notebook === notebook.id) state.filters.notebook = null;
  await refresh();
}

function filter(change) {
  Object.assign(state.filters, change);
  state.offset = 0;
  state.view = "notes";
  refresh();
}

// --------------------------------------------------------------------- notes

async function notesView() {
  const list = await api("GET", "/api/notes" + query({ ...state.filters, offset: state.offset, limit: PAGE }));
  const filtered = Object.values(state.filters).some((value) => value !== null);
  const last = Math.min(list.offset + list.rows.length, list.total);
  const left = h("div", {},
    h("div", { class: "bar" },
      h("button", { class: "main", onclick: () => { state.mode = "new"; state.note = null; refresh(); } }, "New note"),
      h("select", { "aria-label": "Author", onchange: (e) => filter({ author: e.target.value || null }) },
        h("option", { value: "" }, "Anyone"),
        state.users.map((u) => h("option", { value: u.id, selected: state.filters.author === u.id }, u.name)),
      ),
      h("label", { class: "small" },
        h("input", { type: "checkbox", checked: state.filters.pinned === true, onchange: (e) => filter({ pinned: e.target.checked ? true : null }) }),
        " Pinned",
      ),
      filtered && h("button", { onclick: () => filter({ notebook: null, tag: null, author: null, pinned: null }) }, "Clear"),
    ),
    list.rows.map((n) =>
      h("button", { class: "item" + (state.note === n.id ? " on" : ""), onclick: () => openNote(n.id) },
        h("strong", {}, n.pinned ? "★ " : "", n.title, n.stale && h("span", { class: "badge warn" }, "stale")),
        h("p", {}, n.preview),
        h("div", { class: "small muted" },
          `${n.notebook_name} · ${n.author_name} · ${n.words} words`,
          n.todo ? ` · ${n.done}/${n.todo} done` : "", n.links ? ` · ${n.links} links` : "",
        ),
        h("div", { style: "margin-top:4px" }, n.tags.map((t) => h("span", { class: "tag" }, t))),
      ),
    ),
    !list.rows.length && h("p", { class: "muted" }, "No notes match."),
    h("div", { class: "bar small" },
      h("button", { disabled: list.offset === 0, onclick: () => { state.offset = Math.max(0, state.offset - PAGE); refresh(); } }, "Newer"),
      h("span", { class: "muted grow" }, list.total ? `${list.offset + 1} to ${last} of ${list.total}` : "0 notes"),
      h("button", { disabled: last >= list.total, onclick: () => { state.offset += PAGE; refresh(); } }, "Older"),
    ),
  );
  let right;
  if (state.mode === "new") right = noteForm(null);
  else if (state.note) right = await notePane(state.note);
  else right = h("div", { class: "pane muted" }, "Choose a note, or write a new one.");
  return h("div", { class: "split" }, left, right);
}

function openNote(id) {
  state.note = id;
  state.mode = "read";
  state.view = "notes";
  refresh();
}

async function notePane(id) {
  let found;
  try {
    found = await api("GET", "/api/notes/" + id);
  } catch (error) {
    state.note = null;
    return h("div", { class: "pane muted" }, error.message);
  }
  const { row, similar } = found;
  if (state.mode === "edit") return noteForm(row);
  const depth = state.depth || 3;
  const graph = await api("GET", `/api/notes/${id}/graph?depth=${depth}`);
  const others = (await api("GET", "/api/notes?limit=100")).rows.filter((n) => n.id !== id);
  asks("notes_list", "notes_count", "note_get", "note_similar", "note_graph");

  const act = (work) => async (event) => {
    if (event && event.preventDefault) event.preventDefault();
    if ((await attempt(work)) !== undefined) refresh();
  };
  const path = [...row.path].reverse().map((p) => p.name).concat(row.notebook_name).join(" › ");
  return h("article", { class: "pane" },
    h("div", { class: "crumbs" }, path),
    h("h1", {}, row.title, row.stale && h("span", { class: "badge warn" }, "stale")),
    h("div", { class: "small muted" }, `${row.author_name} · ${row.words} words · written ${day(row.created)} · changed ${when(row.updated)}`),
    h("div", { class: "bar", style: "margin-top:10px" },
      h("button", { onclick: act(() => api("POST", `/api/notes/${id}/pin`)) }, row.pinned ? "Unpin" : "Pin"),
      h("button", { onclick: () => { state.mode = "edit"; refresh(); } }, "Edit"),
      h("button", { onclick: act(async () => { await api("DELETE", "/api/notes/" + id); state.note = null; }) }, "Delete"),
    ),
    h("div", { class: "body" }, row.body),

    h("h3", {}, "Tags"),
    h("div", {}, row.tags.map((t) =>
      h("span", { class: "tag" }, t,
        h("button", { class: "quiet", "aria-label": `Remove the tag ${t}`, onclick: act(() => api("POST", `/api/notes/${id}/tags`, { remove: t })) }, "×")),
    )),
    h("form", { class: "inline", onsubmit: (e) => act(() => api("POST", `/api/notes/${id}/tags`, { add: e.target.elements.tag.value }))(e) },
      h("input", { name: "tag", placeholder: "Add a tag", "aria-label": "Add a tag" }), h("button", {}, "Add")),

    h("h3", {}, "Checklist"),
    h("ul", {}, row.checklist.map((item, at) =>
      h("li", {}, h("label", { class: "check" + (item.done ? " done" : "") },
        h("input", { type: "checkbox", checked: item.done, onchange: act(() => api("POST", `/api/notes/${id}/checklist`, { toggle: at + 1 })) }),
        h("span", {}, item.text))),
    )),
    h("form", { class: "inline", onsubmit: (e) => act(() => api("POST", `/api/notes/${id}/checklist`, { add: e.target.elements.item.value }))(e) },
      h("input", { name: "item", placeholder: "Add an item", "aria-label": "Add a checklist item" }), h("button", {}, "Add")),

    h("div", { class: "cols" },
      h("section", {},
        h("h3", {}, "Links to"),
        h("ul", {}, row.links.map((l) =>
          h("li", {}, h("span", { class: "muted" }, l.kind + " "), noteLink(l.note, l.title),
            h("button", { class: "quiet", "aria-label": `Remove the link to ${l.title}`, onclick: act(() => api("DELETE", "/api/links/" + l.id)) }, "×")))),
        !row.links.length && h("p", { class: "muted small" }, "None."),
        h("form", { class: "inline", onsubmit: (e) => act(() => api("POST", "/api/links", {
          source: id, target: e.target.elements.target.value, kind: e.target.elements.kind.value,
        }))(e) },
          h("input", { name: "kind", placeholder: "see also", "aria-label": "Kind of link", style: "max-width:6.5em" }),
          h("select", { name: "target", "aria-label": "Note to link to" }, others.map((n) => h("option", { value: n.id }, n.title))),
          h("button", {}, "Link")),
      ),
      h("section", {},
        h("h3", {}, "Linked from"),
        h("ul", {}, row.backlinks.map((l) => h("li", {}, noteLink(l.note, l.title), h("span", { class: "muted" }, " " + l.kind)))),
        !row.backlinks.length && h("p", { class: "muted small" }, "None."),
      ),
      h("section", {},
        h("h3", {}, "Notes like this one"),
        h("ul", {}, similar.map((s) => h("li", {}, noteLink(s.id, s.title), h("span", { class: "muted small" }, ` ${s.score} · ${s.notebook}`)))),
        !similar.length && h("p", { class: "muted small" }, row.has_vector ? "None." : "This note has no words to compare."),
      ),
      h("section", {},
        h("h3", {}, "Reached by following links ",
          h("select", { "aria-label": "How far to follow links", onchange: (e) => { state.depth = Number(e.target.value); refresh(); } },
            [1, 2, 3, 4, 5].map((d) => h("option", { value: d, selected: d === depth }, `${d} deep`)))),
        h("ul", {}, graph.rows.filter((g) => g.id !== id).map((g) =>
          h("li", { style: `padding-left:${(g.depth - 1) * 14}px` }, noteLink(g.id, g.title), h("span", { class: "muted small" }, ` step ${g.depth}`)))),
        graph.rows.every((g) => g.id === id) && h("p", { class: "muted small" }, "Nothing."),
      ),
    ),

    h("h3", {}, "History"),
    h("ul", { class: "small" }, row.history.map((e) => h("li", {}, `${e.who} ${e.what}`, h("span", { class: "muted" }, " · " + when(e.at))))),
    !row.history.length && h("p", { class: "muted small" }, "Nothing yet."),
  );
}

function noteForm(row) {
  asks(row ? "note_text" : "note_insert", row ? "note_update" : "activity_insert");
  const save = async (event) => {
    event.preventDefault();
    const f = event.target.elements;
    const lines = (text) => text.split("\n").map((line) => line.trim()).filter(Boolean);
    const saved = await attempt(() =>
      row
        ? api("PUT", "/api/notes/" + row.id, { title: f.title.value, body: f.body.value, notebook: f.notebook.value })
        : api("POST", "/api/notes", {
            title: f.title.value, body: f.body.value, notebook: f.notebook.value,
            tags: f.tags.value.split(",").map((t) => t.trim()).filter(Boolean), checklist: lines(f.checklist.value),
          }),
    );
    if (!saved) return;
    state.note = saved.row.id;
    state.mode = "read";
    refresh();
  };
  const chosen = row ? row.notebook : state.filters.notebook;
  return h("form", { class: "pane", onsubmit: save },
    h("label", { class: "field" }, h("span", {}, "Title"), h("input", { name: "title", value: row ? row.title : "", required: true })),
    h("label", { class: "field" }, h("span", {}, "Notebook"),
      h("select", { name: "notebook" }, state.notebooks.map((n) => h("option", { value: n.id, selected: n.id === chosen }, n.name)))),
    h("label", { class: "field" }, h("span", {}, "Body"), h("textarea", { name: "body", rows: 9 }, row ? row.body : "")),
    !row && h("label", { class: "field" }, h("span", {}, "Tags, with commas between"), h("input", { name: "tags" })),
    !row && h("label", { class: "field" }, h("span", {}, "Checklist, one item to a line"), h("textarea", { name: "checklist", rows: 3 })),
    h("div", { class: "bar" },
      h("button", { class: "main" }, row ? "Save" : "Add the note"),
      h("button", { type: "button", onclick: () => { state.mode = "read"; refresh(); } }, "Cancel")),
  );
}

// -------------------------------------------------------------------- search

async function searchView() {
  const { text, within } = state.search;
  const inside = within && state.filters.notebook;
  const found = await api("GET", "/api/search" + query({ q: text, k: 6, notebook: inside || null }));
  asks(inside ? "search_in_notebook" : "search_all", "search_words");
  const picked = state.notebooks.find((n) => n.id === state.filters.notebook);
  const hits = (rows, scored) =>
    rows.length
      ? rows.map((r) =>
          h("button", { class: "item", onclick: () => openNote(r.id) },
            h("strong", {}, r.title, scored && h("span", { class: "badge" }, r.score)),
            h("p", {}, r.preview), h("div", { class: "small muted" }, `${r.notebook} · ${r.author}`)))
      : h("p", { class: "muted" }, "Nothing.");
  return h("div", {},
    h("div", { class: "bar" },
      h("strong", {}, `Search: ${found.query}`),
      picked && h("label", { class: "small" },
        h("input", { type: "checkbox", checked: Boolean(within), onchange: (e) => { state.search.within = e.target.checked; refresh(); } }),
        ` Only in ${picked.name} and below`),
    ),
    h("div", { class: "cards" },
      h("section", {}, h("h3", { class: "muted small" }, "Nearest by meaning"), hits(found.meaning, true)),
      h("section", {}, h("h3", { class: "muted small" }, "Has the words"), hits(found.words, false)),
    ),
  );
}

// ------------------------------------------------------------------ insights

const INSIGHTS = [
  ["notebooks", "By notebook", "Groups through a reference, with a median.", ["notebook", "notes", "words", "median"]],
  ["months", "Written by month", "Groups by month, with a running total.", ["month", "n", "running"]],
  ["authors", "Authors, ranked", "Counts through a reverse relationship, then a rank.", ["rank", "name", "notes", "words", "tags"]],
  ["longest", "Longest in each notebook", "The first row of each partition.", ["notebook", "title", "words"]],
  ["themes", "Closest note from elsewhere", "The middle of a notebook's vectors, searched with.", ["name", "nearest_elsewhere"]],
  ["shared_tags", "Notes that share a tag", "Every pair of notes, joined on a list.", ["tag", "a", "b"]],
  ["todos", "Open items", "One row for every unticked item inside a note.", ["title", "todo", "author"]],
  ["progress", "Checklist progress", "Groups over the items of every list.", ["done", "n"]],
  ["attention", "Pinned or stale", "Two queries as one set, with a stored function.", ["title", "pinned", "stale", "updated"]],
  ["sizes", "By length", "A group key worked out by cases.", ["size", "n"]],
  ["owners", "Who owns what", "An optional capture: a user with no notebook still has a row.", ["name", "notebook"]],
];

async function insightsView() {
  const stats = await api("GET", "/api/stats");
  asks(...INSIGHTS.map(([name]) => "stats_" + name));
  return h("div", { class: "cards" }, INSIGHTS.map(([name, title, why, columns]) => {
    const rows = stats[name].map((row) => ("updated" in row ? { ...row, updated: day(row.updated) } : row));
    return h("section", { class: "card" }, h("h3", {}, title), h("p", { class: "why" }, why), table(rows, columns));
  }));
}

async function activityView() {
  const feed = await api("GET", "/api/activity?limit=40");
  asks("activity_feed");
  return h("section", { class: "card" },
    h("h3", {}, "What happened"),
    h("ul", {}, feed.rows.map((e) =>
      h("li", {}, `${e.who} ${e.what}`, e.note ? [" · ", noteLink(e.note, e.title)] : null, h("span", { class: "muted small" }, " · " + when(e.at))))),
  );
}

// ------------------------------------------------------------------- console

const EXAMPLES = [
  "notes.where { .words > 25 }.sort { .words desc }.select { title, words, author: .author.name }",
  "notebooks.select { name, below: .walk(.children).name }",
  "users.select { name, tags: .written.tags.distinct().count() }.sort { .tags desc }",
  "notes.group_by { author: .author.name }.select { author, n: count(), words: sum(.words) }",
  "notes.where { .wrds > 10 }",
  "notes.where { .id == \"n01\" }.delete()",
];

async function consoleView() {
  const catalogue = await api("GET", "/api/catalogue");
  asks();
  const out = h("div", {});
  const box = h("textarea", { rows: 5, class: "mono", "aria-label": "A query", spellcheck: false }, state.console);
  const go = (what) => async () => {
    state.console = box.value;
    try {
      const answer = await api("POST", "/api/console/" + what, { query: box.value });
      if (what === "check") {
        out.replaceChildren(answer.ok
          ? h("p", { class: "ok" }, `It would run: it ${answer.writes ? "writes to" : "reads"} ${answer.collection}` +
              (answer.parameters.length ? `, and takes ${answer.parameters.join(", ")}.` : "."))
          : problem(answer.problem));
      } else if (what === "explain") {
        out.replaceChildren(...answer.rows.map((row) => h("div", {},
          h("p", { class: "small muted" }, `${row.path}${row.uses_index ? ", from an index" : ", no index"}`), h("pre", {}, row.plan))));
      } else {
        out.replaceChildren(h("p", { class: "small muted" }, `${answer.rows.length} rows`), table(answer.rows));
      }
    } catch (error) {
      out.replaceChildren(problem(error.problem || { code: error.code, message: error.message }));
    }
  };
  const problem = (p) =>
    h("div", { class: "no" },
      h("p", {}, h("strong", {}, (p.code || "refused").replaceAll("_", " ")), ": ", p.message,
        p.line ? ` (line ${p.line}, column ${p.column})` : ""),
      p.suggestion && h("p", {}, "Try ", h("code", {}, p.suggestion), "."));
  const backup = async () => {
    const made = await attempt(() => api("POST", "/api/backup"));
    if (made) toast(`Backup ${made.name} written: ${made.bytes.toLocaleString()} bytes, up to change ${made.committed_lsn}.`);
  };
  return h("div", { class: "split", style: "grid-template-columns:minmax(0,1.6fr) minmax(240px,1fr)" },
    h("section", { class: "card" },
      h("h3", {}, "Ask Owl"),
      h("p", { class: "why" }, "Whatever is typed here is only read: it is checked first, cannot write, and is stopped after two seconds or 5,000 rows."),
      h("select", { "aria-label": "Examples", style: "margin-bottom:8px;max-width:100%", onchange: (e) => { if (e.target.value) box.value = e.target.value; } },
        h("option", { value: "" }, "Examples"), EXAMPLES.map((text) => h("option", { value: text }, text))),
      box,
      h("div", { class: "bar", style: "margin-top:8px" },
        h("button", { onclick: go("check") }, "Check"), h("button", { class: "main", onclick: go("run") }, "Run"),
        h("button", { onclick: go("explain") }, "Explain"), h("span", { class: "grow" }), h("button", { onclick: backup }, "Back up now")),
      out,
    ),
    h("section", { class: "card" },
      h("h3", {}, "What is in the database"),
      catalogue.collections.map((c) => h("details", {},
        h("summary", {}, h("strong", {}, c.name), h("span", { class: "muted small" }, ` ${c.rows} rows`)),
        h("ul", { class: "small mono" },
          c.fields.map((f) => h("li", {}, `${f.name}: ${f.type}`)),
          c.relationships.map((r) => h("li", { class: "muted" }, `.${r.name}: every ${r.from} row whose ${r.by} is this`)),
          c.indexes.map((i) => h("li", { class: "ok" }, `${i.kind} index on ${i.fields.join(", ")}`))))),
      catalogue.functions.length ? h("p", { class: "small" }, "Stored functions: ",
        h("span", { class: "mono" }, catalogue.functions.map((f) => f.signature).join(", "))) : null,
      h("p", { class: "small muted" }, `${catalogue.builtin.length} built-in functions.`),
    ),
  );
}

// ---------------------------------------------------------------------- page

const VIEWS = { notes: notesView, search: searchView, insights: insightsView, activity: activityView, console: consoleView };

function show(view) {
  state.view = view;
  refresh();
}

async function refresh() {
  const turn = (refresh.turn = (refresh.turn || 0) + 1);
  try {
    await loadSide();
    if (state.view === "notes" && !state.note && state.mode !== "new") asks("notes_list", "notes_count", "notebooks", "tags", "users");
    const drawn = await VIEWS[state.view]();
    // A slower answer to an older click is not drawn over a newer one.
    if (turn === refresh.turn) $("main").replaceChildren(drawn);
  } catch (error) {
    $("main").replaceChildren(h("div", { class: "pane no" }, error.message));
  }
}

async function chooseBackend(base) {
  state.base = base;
  try {
    const health = await api("GET", "/api/health");
    const asked = await api("GET", "/api/queries");
    state.queries = Object.fromEntries(asked.rows.map((q) => [q.name, q.query]));
    $("backend").title = `${health.language}, asking Owl ${health.owl.version}`;
    await api("POST", "/api/seed");
  } catch (error) {
    toast(error.message);
  }
  await refresh();
}

function start() {
  const box = $("backend");
  box.replaceChildren(...BACKENDS.map((b) => {
    const base = here ? `${location.protocol}//${location.hostname}:${b.port}` : `http://127.0.0.1:${b.port}`;
    return h("option", { value: base, selected: base === state.base }, b.name);
  }));
  state.base = box.value;
  box.addEventListener("change", () => chooseBackend(box.value));
  $("user").addEventListener("change", (e) => { state.user = e.target.value; refresh(); });
  $("home").addEventListener("click", (e) => { e.preventDefault(); state.note = null; state.mode = "read"; filter({ notebook: null, tag: null, author: null, pinned: null }); });
  $("search").addEventListener("submit", (e) => {
    e.preventDefault();
    const text = e.target.elements.q.value.trim();
    if (!text) return;
    state.search = { text, within: false };
    show("search");
  });
  chooseBackend(state.base);
}

start();
