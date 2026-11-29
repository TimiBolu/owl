"""The notes backend in Python. Standard library only.

It keeps nothing itself: every request becomes one or more of the named
queries in ../../queries.oql, sent to an Owl server over HTTP with their
values as parameters. See ../../README.md for the routes, which are the
same in all four backends.
"""

import json
import math
import os
import random
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

APP = Path(__file__).resolve().parents[2]
OWL = os.environ.get("OWL_URL", "http://127.0.0.1:7979")
TOKEN = os.environ.get("OWL_TOKEN", "notes-dev-token")
PORT = int(os.environ.get("PORT", "8711"))
BACKEND = "python"
LANGUAGE = "Python " + sys.version.split()[0]

TYPES = {".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8", ".css": "text/css; charset=utf-8"}


class ApiError(Exception):
    def __init__(self, status, code, message, problem=None):
        super().__init__(message)
        self.status, self.code, self.message, self.problem = status, code, message, problem

    def body(self):
        error = {"code": self.code, "message": self.message}
        if self.problem is not None:
            error["problem"] = self.problem
        return {"error": error}


def load_queries(path):
    """The queries by name: each runs from its `-- name:` line to the next."""
    queries, name, lines = {}, None, []
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.startswith("-- name:"):
            if name:
                queries[name] = "\n".join(lines).strip()
            name, lines = line[len("-- name:"):].strip(), []
        elif name and not line.startswith("--"):
            lines.append(line)
    if name:
        queries[name] = "\n".join(lines).strip()
    return queries


QUERIES = load_queries(APP / "queries.oql")

# ---------------------------------------------------------------- embedding

STOP = set("the and of to in is it for on with a an that this are be as at by or so then into after how what does who".split())


def embed(text):
    """A note's text as a vector of 64 numbers, the same in every backend.

    Owl stores and searches vectors and does not make them. A real app
    would ask an embedding model; this stands in for one with nothing to
    install: each word adds one, signed, at a place chosen by its hash.
    """
    vector = [0.0] * 64
    # Only the 26 letters are lowered, so that every language does the same.
    for token in re.findall(r"[a-z0-9]+", lower_ascii(text)):
        if len(token) < 2 or token in STOP:
            continue
        h = 2166136261
        for byte in token.encode("ascii"):
            h = ((h ^ byte) * 16777619) & 0xFFFFFFFF
        vector[h % 64] += 1.0 if (h & 0x80000000) == 0 else -1.0
    length = math.sqrt(sum(x * x for x in vector))
    if length == 0:
        return None
    return [round(x / length, 6) for x in vector]


def lower_ascii(text):
    return "".join(chr(ord(c) + 32) if "A" <= c <= "Z" else c for c in text)


def note_vector(title, body, tags):
    return embed(" ".join([title, body, " ".join(tags)]))


def count_words(text):
    return len(text.split())


def new_id(prefix):
    stamp = int(time.time() * 1000)
    digits = "0123456789abcdefghijklmnopqrstuvwxyz"
    out = ""
    while stamp:
        stamp, digit = divmod(stamp, 36)
        out = digits[digit] + out
    return prefix + out + "".join(random.choice(digits) for _ in range(4))


# ---------------------------------------------------------------------- owl


def owl(method, path, body=None):
    """One request to Owl. Gives the status and the JSON it answered with."""
    data = None if body is None else json.dumps(body).encode("utf-8")
    request = urllib.request.Request(OWL + path, data=data, method=method)
    request.add_header("Authorization", "Bearer " + TOKEN)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.status, json.loads(response.read() or b"null")
    except urllib.error.HTTPError as error:
        raw = error.read()
        try:
            return error.code, json.loads(raw)
        except ValueError:
            return error.code, {"error": {"code": "owl_error", "message": raw.decode("utf-8", "replace")}}
    except (urllib.error.URLError, OSError) as error:
        raise ApiError(502, "owl_unreachable", "the Owl server at %s did not answer: %s" % (OWL, error))


def failure(status, answer):
    error = (answer or {}).get("error", {}) if isinstance(answer, dict) else {}
    return ApiError(status, error.get("code", "owl_error"), error.get("message", "Owl refused the request"), error.get("problem"))


def run(name, params=None, transaction=None, **more):
    """Run a named query with its parameters, and give its rows."""
    body = {"query": QUERIES[name], "params": params or {}}
    if transaction is not None:
        body["transaction"] = transaction
    body.update(more)
    status, answer = owl("POST", "/v1/query", body)
    if status != 200:
        raise failure(status, answer)
    return answer["rows"]


def transact(work):
    """Do `work` in one transaction. A commit refused because someone else
    changed the same row is the whole of the work done again, up to three
    times."""
    for attempt in range(3):
        status, answer = owl("POST", "/v1/transactions", {})
        if status != 200:
            raise failure(status, answer)
        tx = answer["transaction"]
        try:
            result = work(tx)
        except Exception:
            owl("POST", "/v1/transactions/%d/rollback" % tx, {})
            raise
        status, answer = owl("POST", "/v1/transactions/%d/commit" % tx, {})
        if status == 200:
            return result
        if status != 409 or attempt == 2:
            raise failure(status, answer)
    raise ApiError(409, "conflict", "the note kept changing under this request")


def record(tx, who, what, note):
    run("activity_insert", {"id": new_id("a"), "note": note, "who": who, "what": what}, tx)


def missing(what, ident):
    return ApiError(404, "not_found", "no %s has the id %s" % (what, ident))


def invalid(message):
    return ApiError(400, "invalid_request", message)


def note_row(ident):
    rows = run("note_get", {"id": ident})
    if not rows:
        raise missing("note", ident)
    return rows[0]


# ----------------------------------------------------------------- handlers


def get_health(req):
    status, answer = owl("GET", "/v1/health")
    return 200, {"backend": BACKEND, "language": LANGUAGE, "owl": answer}


def get_users(req):
    return 200, {"rows": run("users")}


def get_notebooks(req):
    return 200, {"rows": run("notebooks")}


def post_notebook(req):
    name = text_of(req.body.get("name"))
    if not name:
        raise invalid("a notebook needs a name")
    rows = run("notebook_insert", {"id": new_id("nb"), "name": name, "owner": req.user, "parent": req.body.get("parent")})
    return 201, {"row": rows[0]}


def delete_notebook(req, ident):
    if not run("notebook_delete", {"id": ident}):
        raise missing("notebook", ident)
    return 200, {"deleted": ident}


def list_filters(req):
    pinned = req.query.get("pinned")
    return {
        "notebook": req.query.get("notebook") or None,
        "tag": req.query.get("tag") or None,
        "author": req.query.get("author") or None,
        "pinned": None if pinned in (None, "") else pinned == "true",
    }


def get_notes(req):
    filters = list_filters(req)
    offset, limit = whole(req.query.get("offset"), 0, 0, 100000), whole(req.query.get("limit"), 20, 1, 100)
    rows = run("notes_list", dict(filters, offset=offset, limit=limit))
    total = run("notes_count", filters)[0]["count"]
    return 200, {"rows": rows, "total": total, "offset": offset, "limit": limit}


def post_note(req):
    title, body, notebook = text_of(req.body.get("title")), text_of(req.body.get("body")), text_of(req.body.get("notebook"))
    if not title:
        raise invalid("a note needs a title")
    if not notebook:
        raise invalid("a note needs a notebook")
    tags = [text_of(tag) for tag in req.body.get("tags") or [] if text_of(tag)]
    checklist = [{"text": text_of(item), "done": False} for item in req.body.get("checklist") or [] if text_of(item)]
    ident = new_id("n")

    def work(tx):
        run("note_insert", {
            "id": ident, "title": title, "body": body, "notebook": notebook, "author": req.user, "tags": tags,
            "words": count_words(body), "checklist": checklist, "embedding": note_vector(title, body, tags),
        }, tx)
        record(tx, req.user, "created", ident)

    transact(work)
    return 201, {"row": note_row(ident)}


def get_note(req, ident):
    row = note_row(ident)
    # A note with no words to speak of has no vector, and nothing is like it.
    similar = run("note_similar", {"id": ident, "k": 4}) if row["has_vector"] else []
    return 200, {"row": row, "similar": similar[0]["similar"] if similar else []}


def put_note(req, ident):
    title, body, notebook = req.body.get("title"), req.body.get("body"), req.body.get("notebook")
    if title is not None and not text_of(title):
        raise invalid("a note needs a title")

    def work(tx):
        rows = run("note_text", {"id": ident}, tx)
        if not rows:
            raise missing("note", ident)
        now = rows[0]
        new_title = now["title"] if title is None else text_of(title)
        new_body = now["body"] if body is None else text_of(body)
        run("note_update", {
            "id": ident, "title": new_title, "body": new_body, "notebook": notebook or None,
            "words": count_words(new_body), "embedding": note_vector(new_title, new_body, now["tags"]),
        }, tx)
        record(tx, req.user, "edited", ident)

    transact(work)
    return 200, {"row": note_row(ident)}


def delete_note(req, ident):
    def work(tx):
        rows = run("note_delete", {"id": ident}, tx)
        if not rows:
            raise missing("note", ident)
        record(tx, req.user, "deleted " + rows[0]["title"], None)

    transact(work)
    return 200, {"deleted": ident}


def post_pin(req, ident):
    def work(tx):
        rows = run("note_pin", {"id": ident}, tx)
        if not rows:
            raise missing("note", ident)
        record(tx, req.user, "pinned" if rows[0]["pinned"] else "unpinned", ident)
        return rows[0]

    return 200, {"row": transact(work)}


def post_tags(req, ident):
    add, remove = text_of(req.body.get("add")), text_of(req.body.get("remove"))
    if bool(add) == bool(remove):
        raise invalid("give a tag to add or a tag to remove")

    def work(tx):
        rows = run("tag_add" if add else "tag_remove", {"id": ident, "tag": add or remove}, tx)
        if not rows:
            raise missing("note", ident)
        # The tags are part of what a note is about.
        now = run("note_text", {"id": ident}, tx)[0]
        run("note_embedding", {"id": ident, "embedding": note_vector(now["title"], now["body"], now["tags"])}, tx)
        record(tx, req.user, ("tagged " + add) if add else ("untagged " + remove), ident)
        return rows[0]

    return 200, {"row": transact(work)}


def post_checklist(req, ident):
    add, toggle = text_of(req.body.get("add")), req.body.get("toggle")
    if bool(add) == (toggle is not None):
        raise invalid("give an item to add or the place of one to toggle")

    def work(tx):
        if add:
            rows = run("checklist_add", {"id": ident, "text": add}, tx)
        else:
            rows = run("checklist_toggle", {"id": ident, "place": whole(toggle, 0, 1, 10000)}, tx)
        if not rows:
            raise missing("note", ident)
        record(tx, req.user, "added an item" if add else "ticked an item", ident)
        return rows[0]

    return 200, {"row": transact(work)}


def get_graph(req, ident):
    note_row(ident)
    return 200, {"rows": run("note_graph", {"id": ident, "depth": whole(req.query.get("depth"), 3, 1, 10)})}


def post_link(req):
    source, target = text_of(req.body.get("source")), text_of(req.body.get("target"))
    kind = text_of(req.body.get("kind")) or "see also"
    if not source or not target or source == target:
        raise invalid("a link runs from one note to another")
    ident = new_id("l")

    def work(tx):
        run("link_insert", {"id": ident, "source": source, "target": target, "kind": kind}, tx)
        record(tx, req.user, "linked to " + target, source)

    transact(work)
    return 201, {"row": {"id": ident}}


def delete_link(req, ident):
    if not run("link_delete", {"id": ident}):
        raise missing("link", ident)
    return 200, {"deleted": ident}


def get_search(req):
    q = text_of(req.query.get("q"))
    if not q:
        raise invalid("say what to search for")
    k = whole(req.query.get("k"), 5, 1, 50)
    notebook = req.query.get("notebook") or None
    vector = embed(q)
    meaning = []
    if vector is not None:
        if notebook:
            meaning = run("search_in_notebook", {"q": vector, "k": k, "notebook": notebook})
        else:
            meaning = run("search_all", {"q": vector, "k": k})
    words = run("search_words", {"pattern": "%" + q + "%", "k": k})
    return 200, {"query": q, "meaning": meaning, "words": words}


def get_tags(req):
    return 200, {"rows": run("tags")}


STATS = ["notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"]


def get_stats(req):
    return 200, {name: run("stats_" + name) for name in STATS}


def get_activity(req):
    return 200, {"rows": run("activity_feed", {"limit": whole(req.query.get("limit"), 20, 1, 200)})}


def get_catalogue(req):
    status, answer = owl("GET", "/v1/catalogue")
    if status != 200:
        raise failure(status, answer)
    return 200, answer


def console_text(req):
    query = text_of(req.body.get("query"))
    if not query:
        raise invalid("write a query")
    return query


def post_check(req):
    status, answer = owl("POST", "/v1/check", {"query": console_text(req)})
    if status != 200:
        raise failure(status, answer)
    return 200, answer


def console_run(query):
    # What a person types is only ever read, and only for so long.
    status, answer = owl("POST", "/v1/query", {"query": query, "read_only": True, "max_ms": 2000, "max_rows": 5000})
    if status != 200:
        raise failure(status, answer)
    return 200, {"rows": answer["rows"]}


def post_run(req):
    return console_run(console_text(req))


def post_explain(req):
    return console_run(console_text(req).rstrip().rstrip(";") + "\n.explain()")


def post_backup(req):
    status, answer = owl("POST", "/v1/backups", {})
    if status != 200:
        raise failure(status, answer)
    return 200, answer


def post_seed(req):
    if run("seeded")[0]["count"] > 0:
        return 200, {"seeded": False}
    seed = json.loads((APP / "seed.json").read_text(encoding="utf-8"))
    for note in seed["notes"]:
        note["words"] = count_words(note["body"])
        note["embedding"] = note_vector(note["title"], note["body"], note["tags"])
    counts = {}
    for collection in ["users", "notebooks", "notes", "links"]:
        status, answer = owl("POST", "/v1/insert", {"collection": collection, "documents": seed[collection]})
        if status != 200:
            raise failure(status, answer)
        counts[collection] = answer["inserted"]
    return 200, {"seeded": True, "inserted": counts}


def get_queries(req):
    """The app's own queries, so the page can show what it asked."""
    return 200, {"rows": [{"name": name, "query": QUERIES[name]} for name in sorted(QUERIES)]}


def get_embed(req):
    return 200, {"vector": embed(text_of(req.query.get("text")))}


def text_of(value):
    return value.strip() if isinstance(value, str) else ""


def whole(value, default, least, most):
    try:
        number = int(value)
    except (TypeError, ValueError):
        return default
    return max(least, min(most, number))


# A route is a method, the parts of its path, and what answers it. A part
# that begins with a colon stands for an id.
ROUTES = [
    ("GET", "/api/health", get_health),
    ("GET", "/api/users", get_users),
    ("GET", "/api/notebooks", get_notebooks),
    ("POST", "/api/notebooks", post_notebook),
    ("DELETE", "/api/notebooks/:id", delete_notebook),
    ("GET", "/api/notes", get_notes),
    ("POST", "/api/notes", post_note),
    ("GET", "/api/notes/:id", get_note),
    ("PUT", "/api/notes/:id", put_note),
    ("DELETE", "/api/notes/:id", delete_note),
    ("POST", "/api/notes/:id/pin", post_pin),
    ("POST", "/api/notes/:id/tags", post_tags),
    ("POST", "/api/notes/:id/checklist", post_checklist),
    ("GET", "/api/notes/:id/graph", get_graph),
    ("POST", "/api/links", post_link),
    ("DELETE", "/api/links/:id", delete_link),
    ("GET", "/api/search", get_search),
    ("GET", "/api/tags", get_tags),
    ("GET", "/api/stats", get_stats),
    ("GET", "/api/activity", get_activity),
    ("GET", "/api/catalogue", get_catalogue),
    ("POST", "/api/console/check", post_check),
    ("POST", "/api/console/run", post_run),
    ("POST", "/api/console/explain", post_explain),
    ("POST", "/api/backup", post_backup),
    ("POST", "/api/seed", post_seed),
    ("GET", "/api/queries", get_queries),
    ("GET", "/api/embed", get_embed),
]


def find_route(method, path):
    parts = path.strip("/").split("/")
    for route_method, pattern, handler in ROUTES:
        wanted = pattern.strip("/").split("/")
        if route_method != method or len(wanted) != len(parts):
            continue
        ids = []
        for want, part in zip(wanted, parts):
            if want.startswith(":"):
                ids.append(urllib.parse.unquote(part))
            elif want != part:
                break
        else:
            return handler, ids
    return None, []


class Request:
    pass


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def send_json(self, status, body):
        data = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.cors()
        self.end_headers()
        self.wfile.write(data)

    def cors(self):
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type, X-User")

    def do_OPTIONS(self):
        self.send_response(204)
        self.cors()
        self.send_header("Content-Length", "0")
        self.end_headers()

    def serve_file(self, path):
        name = "index.html" if path in ("", "/") else path.lstrip("/")
        file = (APP / "web" / name).resolve()
        if (APP / "web").resolve() not in file.parents or not file.is_file():
            return self.send_json(404, {"error": {"code": "not_found", "message": "there is nothing at " + path}})
        data = file.read_bytes()
        self.send_response(200)
        self.send_header("Content-Type", TYPES.get(file.suffix, "application/octet-stream"))
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)

    def answer(self, method):
        url = urllib.parse.urlsplit(self.path)
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        if not url.path.startswith("/api/"):
            return self.serve_file(url.path) if method == "GET" else self.send_json(404, {"error": {"code": "not_found", "message": "there is nothing at " + url.path}})
        handler, ids = find_route(method, url.path)
        if handler is None:
            return self.send_json(404, {"error": {"code": "not_found", "message": "there is nothing at " + method + " " + url.path}})
        req = Request()
        req.query = {key: values[-1] for key, values in urllib.parse.parse_qs(url.query, keep_blank_values=True).items()}
        req.user = self.headers.get("X-User") or "ada"
        try:
            req.body = json.loads(raw) if raw else {}
            if not isinstance(req.body, dict):
                raise ValueError("not an object")
        except ValueError:
            return self.send_json(400, {"error": {"code": "invalid_request", "message": "the body is not a JSON object"}})
        try:
            status, body = handler(req, *ids)
        except ApiError as error:
            status, body = error.status, error.body()
        self.send_json(status, body)

    def do_GET(self):
        self.answer("GET")

    def do_POST(self):
        self.answer("POST")

    def do_PUT(self):
        self.answer("PUT")

    def do_DELETE(self):
        self.answer("DELETE")


if __name__ == "__main__":
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    print("notes (%s) on http://127.0.0.1:%d, asking Owl at %s" % (BACKEND, PORT, OWL), flush=True)
    server.serve_forever()
