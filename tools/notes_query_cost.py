"""Measure the Notes hierarchy filter against an equivalent subtree membership query.

Build owl-server in release mode first. Run from the repository root, for example
python3 tools/notes_query_cost.py --notes 16000. All measurements use a private
loopback server and a temporary database. The subtree comparison uses static data.
"""

import argparse
import json
from pathlib import Path
import re
import socket
import statistics
import subprocess
import tempfile
import time
from contextlib import contextmanager
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


APP = Path("apps/notes")
PREDICATE = "($notebook == null || .notebook == $notebook || .notebook.walk(.parent).id contains $notebook)"


@contextmanager
def server(directory):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    url = f"http://127.0.0.1:{port}/v1/"
    process = subprocess.Popen(
        ["target/release/owl-server", "--data", str(directory / "notes.owl"),
         "--listen", f"127.0.0.1:{port}"],
        stdout=subprocess.DEVNULL,
        # Avoid inheriting database, cloud or access settings from a developer server.
        env={},
    )
    try:
        for _ in range(200):
            if process.poll() is not None:
                raise RuntimeError("test server exited")
            try:
                with urlopen(url + "health", timeout=1):
                    break
            except URLError:
                time.sleep(0.05)
        else:
            raise RuntimeError("test server did not become ready")

        def post(path, **data):
            request = Request(url + path, data=json.dumps(data).encode(),
                              headers={"Content-Type": "application/json"})
            try:
                with urlopen(request, timeout=120) as response:
                    return json.load(response)
            except HTTPError as error:
                raise RuntimeError(error.read().decode()) from error

        yield post
    finally:
        if process.poll() is None:
            process.terminate()
        process.wait()


def seed(post, count):
    post("script", source=(APP / "schema.oql").read_text())
    post("query", query='users.insert {id:"u", name:"U", email:"u@test"}')
    for i in range(13):
        parent = "null" if i in (0, 12) else f'"b{i - 1}"'
        post("query", query=f'notebooks.insert {{id:"b{i}", name:"B", owner:"u", parent:{parent}}}')
    for start in range(0, count, 100):
        rows = [
            f'{{id:"n{i:05}", title:"N", body:"body", author:"u", notebook:"b{11 if i % 5 else 12}", '
            'tags:[], words:1, checklist:[]}'
            for i in range(start, min(start + 100, count))
        ]
        post("query", query="notes.insert [" + ",".join(rows) + "].select { id }")


def measure(run):
    times = []
    for _ in range(6):
        start = time.perf_counter()
        rows = run()
        times.append(1000 * (time.perf_counter() - start))
    return rows, round(times[0], 2), round(statistics.median(times[1:]), 2)


def benchmark(post, count):
    parts = re.split(r"^-- name: (\w+)\s*$", (APP / "queries.oql").read_text(), flags=re.M)
    queries = {k: "\n".join(s for s in v.splitlines() if not s.startswith("--")).strip()
               for k, v in zip(parts[1::2], parts[2::2])}
    answers = {}
    for book in (None, "b0", "b11", "b12", "absent"):
        params = dict(notebook=book, tag=None, author=None, pinned=None, offset=0, limit=20)
        side = (count + 4) // 5
        matches = {None: count, "b0": count-side, "b11": count-side, "b12": side, "absent": 0}[book]
        for name in ("notes_list", "notes_count"):
            rows, first, warm = measure(lambda: post("query", query=queries[name], params=params)["rows"])
            if name == "notes_list":
                assert len(rows) == min(20, matches)
            else:
                assert rows == [{"count": matches}]
            print(book, name, matches, first, warm)
            if book == "b0":
                answers[name] = rows

    params["notebook"] = "b0"
    for name, expected in answers.items():
        assert PREDICATE in queries[name]
        rewritten = queries[name].replace(PREDICATE, "($books contains .notebook.id)")

        def descendants_once():
            rows = post("query", query="notebooks.where { .id == $notebook }.walk(.children).select { id }",
                        params={"notebook": "b0"})["rows"]
            books = ["b0"] + [r["id"] for r in rows]
            assert set(books) == {f"b{i}" for i in range(12)}
            return post("query", query=rewritten, params=dict(params, books=books))["rows"]

        rows, first, warm = measure(descendants_once)
        assert rows == expected
        print("descendants-once", name, first, warm)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--notes", type=int, default=4000)
    args = parser.parse_args()
    if args.notes <= 0:
        parser.error("--notes must be positive")
    with tempfile.TemporaryDirectory(prefix="owl-notes-cost-") as temporary:
        directory = Path(temporary)
        with server(directory) as post:
            seed(post, args.notes)
        with server(directory) as post:
            print("notebook query matching_notes first_ms warm_median_ms")
            benchmark(post, args.notes)
            print("database_bytes", sum(f.stat().st_size for f in directory.rglob("*") if f.is_file()))
