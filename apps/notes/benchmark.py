"""Time the same requests through each backend, and straight to Owl.

    python3 apps/notes/benchmark.py

The question is what each language adds: its framework and its Owl driver.
So every request is also made straight to Owl, as the same named queries the
backend would send, and the difference is what the backend cost.

It starts its own Owl server on a new database and its own copy of each
backend, so nothing else is touched, and stops them all when it is done.
Build first what is built (see the README): the Owl server, the Node
backend's `dist`, the Go and Rust binaries, the Python virtual environment.

One client asks one request at a time, so these are times for one request
and not a measure of how many a backend can serve at once. The requests go
round the targets in turn, so that whatever else the machine is doing falls
on all of them alike.

The results are written to `web/public/benchmarks.json`, which the page
shows under Benchmarks once it is built again.

Standard library only.
"""

import argparse
import datetime
import http.client
import json
import os
import pathlib
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.parse

APP = pathlib.Path(__file__).resolve().parent
REPO = APP.parent.parent
TOKEN = "notes-dev-token"  # A made-up value for a server on this machine.
OWL_PORT = 7990
BACKENDS = [
    # name, port, what it is built on, how it was built, command
    ("python", 8731, "FastAPI on the Python driver", "CPython, as installed",
     [str(APP / "backends/python/.venv/bin/python"), "-m", "notes_backend"], APP / "backends/python"),
    ("node", 8732, "Fastify on the TypeScript driver", "Node.js, compiled with tsc",
     ["node", str(APP / "backends/node/dist/server.js")], APP / "backends/node"),
    ("go", 8733, "Gin on the Go driver", "go build",
     [str(APP / "backends/go/notes-go")], APP / "backends/go"),
    ("rust", 8734, "axum on the Rust driver", "cargo build --release",
     [str(REPO / "target/release/notes-rust")], REPO),
]


def load_queries(path):
    queries, name, lines = {}, None, []
    for line in path.read_text().split("\n"):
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


class Connection:
    """One kept connection to one server."""

    def __init__(self, port, headers=None):
        self.port, self.headers, self.http = port, headers or {}, None

    def ask(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        headers = dict(self.headers)
        if data is not None:
            headers["Content-Type"] = "application/json"
        for attempt in (0, 1):
            try:
                if self.http is None:
                    self.http = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
                self.http.request(method, path, body=data, headers=headers)
                response = self.http.getresponse()
                text = response.read()
                break
            except (http.client.HTTPException, OSError):
                # The server closed a connection it had kept. Ask again once.
                self.http = None
                if attempt:
                    raise
        if response.status >= 400:
            raise RuntimeError("%s %s on port %d: %d %s" % (method, path, self.port, response.status, text[:300]))
        return json.loads(text) if text else None


class Owl(Connection):
    def __init__(self):
        super().__init__(OWL_PORT, {"Authorization": "Bearer " + TOKEN})

    def run(self, name, params=None, transaction=None):
        body = {"query": QUERIES[name], "params": params or {}}
        if transaction is not None:
            body["transaction"] = transaction
        return self.ask("POST", "/v1/query", body)["rows"]


def new_id(prefix):
    digits = "0123456789abcdefghijklmnopqrstuvwxyz"
    number, text = int(time.time() * 1000), ""
    while number:
        number, digit = divmod(number, 36)
        text = digits[digit] + text
    return prefix + text + "".join(random.choice(digits) for _ in range(4))


def operations(vector, scratch):
    """Each request: what a backend is asked, and the same asked of Owl."""
    none = {"notebook": None, "tag": None, "author": None, "pinned": None}
    stats = ["notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention",
             "sizes", "owners"]

    def pin(owl):
        tx = owl.ask("POST", "/v1/transactions", {})["transaction"]
        owl.run("note_pin", {"id": scratch}, tx)
        owl.run("activity_insert", {"id": new_id("a"), "note": scratch, "who": "ada", "what": "pinned"}, tx)
        owl.ask("POST", "/v1/transactions/%s/commit" % tx, {})

    return [
        ("no_owl", "Answer without Owl", "The list of the app's queries, from memory. The framework alone.",
         0, ("GET", "/api/queries", None), lambda owl: None),
        ("one_query", "One query", "The tags and how many notes carry each.",
         1, ("GET", "/api/tags", None), lambda owl: owl.run("tags")),
        ("list", "List notes", "A page of six notes, and the count of all that match.",
         2, ("GET", "/api/notes?limit=6", None),
         lambda owl: (owl.run("notes_list", dict(none, offset=0, limit=6)), owl.run("notes_count", none))),
        ("open", "Open a note", "A note with everything around it, and the notes most like it.",
         2, ("GET", "/api/notes/n01", None),
         lambda owl: (owl.run("note_get", {"id": "n01"}), owl.run("note_similar", {"id": "n01", "k": 4}))),
        ("search", "Search", "By meaning and by the words. The backend also makes the vector.",
         2, ("GET", "/api/search?q=" + urllib.parse.quote("vector index") + "&k=5", None),
         lambda owl: (owl.run("search_all", {"q": vector, "k": 5}),
                      owl.run("search_words", {"pattern": "%vector index%", "k": 5}))),
        ("insights", "Insights",
         "Eleven queries. The Node backend asks them all at once; the others, and Owl directly, one after another.",
         11, ("GET", "/api/stats", None), lambda owl: [owl.run("stats_" + name) for name in stats]),
        ("write", "Pin a note", "A transaction: begin, the change, its activity row, commit.",
         4, ("POST", "/api/notes/%s/pin" % scratch, None), pin),
    ]


def wait_for(port, path, headers=None, seconds=60):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            return Connection(port, headers).ask("GET", path)
        except Exception:
            time.sleep(0.25)
    raise SystemExit("nothing answered on port %d within %d seconds" % (port, seconds))


def summary(times):
    ordered = sorted(times)
    return {
        "median_ms": round(statistics.median(ordered), 3),
        "p95_ms": round(ordered[min(len(ordered) - 1, int(len(ordered) * 0.95))], 3),
        "mean_ms": round(statistics.fmean(ordered), 3),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--rounds", type=int, default=300, help="timed requests of each kind to each target")
    parser.add_argument("--warmup", type=int, default=30, help="untimed requests of each kind first")
    parser.add_argument("--owl-bin", default=None, help="the owl-server to run (default: target/release, else target/debug)")
    parser.add_argument("--out", default=str(APP / "web/public/benchmarks.json"))
    args = parser.parse_args()

    release, debug = REPO / "target/release/owl-server", REPO / "target/debug/owl-server"
    owl_bin = pathlib.Path(args.owl_bin) if args.owl_bin else (release if release.exists() else debug)
    for needed in [owl_bin] + [pathlib.Path(command[0]) for _, _, _, _, command, _ in BACKENDS if "/" in command[0]]:
        if not needed.exists():
            raise SystemExit("%s is missing: build it first (see the README)" % needed)
    owl_build = "release" if "release" in owl_bin.parts else "debug" if "debug" in owl_bin.parts else "unknown"

    scratch_dir = pathlib.Path(tempfile.mkdtemp(prefix="owl-notes-bench-"))
    started = []
    try:
        log = open(scratch_dir / "servers.log", "w")
        started.append(subprocess.Popen(
            [str(owl_bin), "--data", str(scratch_dir / "notes.owl"), "--listen", "127.0.0.1:%d" % OWL_PORT,
             "--token", TOKEN], stdout=log, stderr=log))
        owl_health = wait_for(OWL_PORT, "/v1/health")
        owl = Owl()
        owl.ask("POST", "/v1/script", {"source": (APP / "schema.oql").read_text()})

        environment = dict(os.environ, OWL_URL="http://127.0.0.1:%d" % OWL_PORT, OWL_TOKEN=TOKEN, NOTES_APP=str(APP))
        targets = {}
        for name, port, _, _, command, folder in BACKENDS:
            started.append(subprocess.Popen(command, cwd=folder, env=dict(environment, PORT=str(port)),
                                            stdout=log, stderr=log))
        health = {}
        for name, port, _, _, _, _ in BACKENDS:
            health[name] = wait_for(port, "/api/health")
            targets[name] = Connection(port)
        targets["python"].ask("POST", "/api/seed")

        vector = targets["python"].ask("GET", "/api/embed?text=" + urllib.parse.quote("vector index"))["vector"]
        scratch = targets["python"].ask("POST", "/api/notes", {
            "title": "Benchmark scratch", "body": "A note for the benchmark to pin.", "notebook": "personal"})["row"]["id"]
        plan = operations(vector, scratch)
        notes = owl.run("notes_count", {"notebook": None, "tag": None, "author": None, "pinned": None})[0]["count"]

        load_before = os.getloadavg()[0]
        times = {name: {op[0]: [] for op in plan} for name in ["owl"] + list(targets)}
        for op_id, title, _, _, (method, path, body), direct in plan:
            for round_number in range(-args.warmup, args.rounds):
                # A different target goes first each round.
                order = ["owl"] + list(targets)
                shift = round_number % len(order)
                for name in order[shift:] + order[:shift]:
                    begun = time.perf_counter_ns()
                    if name == "owl":
                        direct(owl)
                    else:
                        targets[name].ask(method, path, body)
                    if round_number >= 0:
                        times[name][op_id].append((time.perf_counter_ns() - begun) / 1e6)
            print("%-20s %s" % (title, "  ".join(
                "%s %.2f" % (name, statistics.median(times[name][op_id])) for name in times)), flush=True)
        load_after = os.getloadavg()[0]

        results = {name: {op_id: summary(samples) for op_id, samples in per.items()} for name, per in times.items()}
        report = {
            "measured_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
            "machine": {
                "system": "%s %s" % (platform.system(), platform.release()),
                "processor": platform.machine(),
                "cores": os.cpu_count(),
                "load_before": round(load_before, 2),
                "load_after": round(load_after, 2),
            },
            "method": {
                "rounds": args.rounds, "warmup": args.warmup, "notes": notes,
                "client": "one Python client, one request at a time, a kept connection to each target",
            },
            "owl": {"version": owl_health.get("version"), "build": owl_build},
            "operations": [
                {"id": op_id, "name": title, "what": what, "owl_calls": calls}
                for op_id, title, what, calls, _, _ in plan
            ],
            "targets": [{"name": "owl", "label": "Owl directly", "stack": "the same queries, sent straight to Owl",
                         "build": owl_build + " build"}] + [
                {"name": name, "label": name, "stack": stack, "build": build,
                 "language": health[name].get("language")}
                for name, _, stack, build, _, _ in BACKENDS
            ],
            "results": results,
        }
        out = pathlib.Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(report, indent=2) + "\n")
        print("written to", out)
    finally:
        for process in started:
            process.terminate()
        for process in started:
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
        shutil.rmtree(scratch_dir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
