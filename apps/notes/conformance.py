"""One scenario, run against every backend, with their answers compared.

    python3 conformance.py http://127.0.0.1:8711 http://127.0.0.1:8712 ...

Each backend is put through the same requests: reads of the seeded notes,
then a note made, edited, tagged, ticked, linked, searched for and deleted
again, then the console, a backup and the mistakes a client can make. Every
answer is held to what it should be, and then the backends' answers are
compared with one another, with the ids and times they made up masked. The
database is left as it was found.

Standard library only.
"""

import datetime
import json
import re
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request

MADE_ID = re.compile(r"^(n|a|l|nb)[0-9a-z]{10,}$")
TODAY = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
YESTERDAY = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=1)).strftime("%Y-%m-%d")


class Failed(Exception):
    pass


class Client:
    def __init__(self, base):
        self.base = base.rstrip("/")
        self.said = []  # every answer, masked, to compare with the other backends

    def call(self, method, path, body=None, user="ada", raw=None, keep=True):
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        request = urllib.request.Request(self.base + path, data=data, method=method)
        request.add_header("X-User", user)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                status, text = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, text = error.code, error.read()
        try:
            answer = json.loads(text) if text else None
        except ValueError:
            raise Failed("%s %s answered %d with something that is not JSON: %r" % (method, path, status, text[:200]))
        if keep:
            self.said.append(("%s %s" % (method, mask_path(path)), status, mask(answer)))
        return status, answer

    def ok(self, method, path, body=None, expect=200, **more):
        status, answer = self.call(method, path, body, **more)
        if status != expect:
            raise Failed("%s %s: expected %d, got %d: %s" % (method, path, expect, status, json.dumps(answer)[:400]))
        return answer

    def refused(self, method, path, body, status, code, **more):
        got, answer = self.call(method, path, body, **more)
        found = (answer or {}).get("error", {}).get("code")
        if got != status or found != code:
            raise Failed("%s %s: expected %d %s, got %d %s: %s" % (method, path, status, code, got, found, json.dumps(answer)[:300]))
        return answer


def mask_path(path):
    return "/".join("<id>" if MADE_ID.match(part.split("?")[0]) else part for part in path.split("/"))


def mask(value, key=None):
    """An answer with what a backend made up taken out: ids, and times of today."""
    if isinstance(value, dict):
        if key is None and set(value) >= {"backend", "language"}:
            value = dict(value, backend="<backend>", language="<language>")
        return {name: mask(inner, name) for name, inner in value.items()}
    if isinstance(value, list):
        return [mask(inner, key) for inner in value]
    if isinstance(value, str):
        if MADE_ID.match(value):
            return "<id>"
        if value.startswith(TODAY) or value.startswith(YESTERDAY):
            return "<now>"
        if key in ("what", "message") and re.search(r"\b(n|a|l|nb)[0-9a-z]{10,}\b", value):
            return re.sub(r"\b(n|a|l|nb)[0-9a-z]{10,}\b", "<id>", value)
        if key == "name" and value.startswith("backup-"):
            return "<backup>"
    if key in ("bytes", "committed_lsn", "files") and isinstance(value, int):
        return "<n>"
    return value


def check(condition, message):
    if not condition:
        raise Failed(message)


def sweep(c):
    """Remove what an earlier run of this left behind when it stopped part way."""
    for note in c.call("GET", "/api/notes?limit=100", keep=False)[1]["rows"]:
        if note["title"] == "Zanzibar itinerary":
            c.call("DELETE", "/api/notes/" + note["id"], keep=False)
    for notebook in c.call("GET", "/api/notebooks", keep=False)[1]["rows"]:
        if notebook["name"] == "Conformance":
            c.call("DELETE", "/api/notebooks/" + notebook["id"], keep=False)


def scenario(c):
    health = c.ok("GET", "/api/health")
    check(health["owl"]["status"] == "ok" and health["backend"], "health: %r" % health)
    c.ok("POST", "/api/seed")
    sweep(c)

    # The embedding is the one thing each backend works out for itself.
    vectors = []
    for text in ["Jollof rice with fried plantain", "THE Database, and its INDEX!", "naïve café déjà vu", "of the and", "", "a1 b2 c3 " * 40]:
        vector = c.ok("GET", "/api/embed?text=" + urllib.parse.quote(text), keep=False)["vector"]
        check(vector is None or len(vector) == 64, "an embedding is 64 numbers or nothing")
        vectors.append(vector)
    check(vectors[3] is None and vectors[4] is None, "words that carry nothing make no vector")

    # Reads of the seeded notes.
    users = c.ok("GET", "/api/users")["rows"]
    check([u["id"] for u in users] == ["ada", "ben", "chi", "dee"], "users by name")
    check(users[1]["notes"] == 5 and users[3]["notebooks"] == 0, "a reverse relationship, counted")
    notebooks = {n["id"]: n for n in c.ok("GET", "/api/notebooks")["rows"]}
    check(notebooks["work"]["below"] == 3 and notebooks["work"]["all_notes"] == 8, "a tree walked: %r" % notebooks["work"])
    check(notebooks["owl"]["parent"] == "projects" and notebooks["work"]["parent"] is None, "parents")

    listed = c.ok("GET", "/api/notes?limit=5")
    check(listed["total"] == 14 and len(listed["rows"]) == 5, "a page of five of fourteen")
    check([n["id"] for n in listed["rows"][:2]] == ["n05", "n01"], "pinned first, then newest")
    check(listed["rows"][0]["todo"] == 4 and listed["rows"][0]["done"] == 1, "a list inside a row, counted")
    second = c.ok("GET", "/api/notes?limit=5&offset=5")
    check(not {n["id"] for n in listed["rows"]} & {n["id"] for n in second["rows"]}, "the next page is other notes")
    check(c.ok("GET", "/api/notes?notebook=work&limit=50")["total"] == 8, "a notebook and all below it")
    check(c.ok("GET", "/api/notes?notebook=recipes")["total"] == 3, "one notebook")
    check(c.ok("GET", "/api/notes?tag=cooking")["total"] == 3, "by tag")
    check(c.ok("GET", "/api/notes?author=ben&tag=planning")["total"] == 2, "two filters together")
    check(c.ok("GET", "/api/notes?pinned=true")["total"] == 2, "pinned only")
    check(c.ok("GET", "/api/notes?notebook=work&tag=meeting&author=chi")["total"] == 1, "three filters")

    note = c.ok("GET", "/api/notes/n01")
    row = note["row"]
    check("embedding" not in row and row["has_vector"] is True, "every field but the vector")
    check([p["id"] for p in row["path"]] == ["projects", "work"], "the way up the tree: %r" % row["path"])
    check([b["note"] for b in row["backlinks"]] == ["n05", "n07"] and [l["note"] for l in row["links"]] == ["n04"], "both ways along links")
    check(len(note["similar"]) == 4 and all(s["id"] != "n01" for s in note["similar"]), "notes like this one, itself left out")
    check(row["stale"] is False and c.ok("GET", "/api/notes/n14")["row"]["stale"] is True, "a stored function")

    graph = c.ok("GET", "/api/notes/n05/graph?depth=2")["rows"]
    check([(g["id"], g["depth"]) for g in graph] == [("n01", 1), ("n04", 1), ("n02", 2)], "a walk to depth two: %r" % graph)
    check(len(c.ok("GET", "/api/notes/n05/graph?depth=9")["rows"]) == 5, "a walk as far as it goes")

    found = c.ok("GET", "/api/search?q=" + urllib.parse.quote("cooking rice with tomato") + "&k=3")
    check(found["meaning"][0]["id"] == "n08" and len(found["meaning"]) == 3, "the nearest by meaning: %r" % found["meaning"])
    check(found["words"] == [], "no note holds that whole phrase")
    within = c.ok("GET", "/api/search?q=database%20storage&notebook=personal&k=5")
    check(within["meaning"][0]["id"] == "n11", "the nearest within a notebook and below it")
    check(all(m["notebook"] in ("Personal", "Recipes", "Reading") for m in within["meaning"]), "only that notebook's notes")
    check([w["id"] for w in c.ok("GET", "/api/search?q=RICE")["words"]] == ["n13", "n10", "n08"], "by the words, whatever their case")
    check(c.ok("GET", "/api/search?q=of%20the")["meaning"] == [], "nothing to search by meaning for")
    c.refused("GET", "/api/search?q=", None, 400, "invalid_request")

    ordered = c.ok("POST", "/api/console/run", {"query": "notes.limit(1).select { title, words, id }"})["rows"]
    check(list(ordered[0]) == ["title", "words", "id"], "fields in the order asked for: %r" % list(ordered[0]))
    asked = c.ok("GET", "/api/queries")["rows"]
    check(len(asked) > 30 and [q["name"] for q in asked] == sorted(q["name"] for q in asked), "the app's queries, by name")
    tags = c.ok("GET", "/api/tags")["rows"]
    check(tags[0] == {"tag": "database", "n": 4} and len(tags) == 13, "tags counted: %r" % tags[:2])
    stats = c.ok("GET", "/api/stats")
    check(stats["months"][-1] == {"month": "2026-11", "n": 4, "running": 14}, "a running total")
    check(stats["authors"][0]["name"] == "Ben Carter" and stats["authors"][0]["rank"] == 1, "a rank")
    check(len(stats["longest"]) == 7 and all(r["place"] == 1 for r in stats["longest"]), "the first of each partition")
    check({"tag": "cooking", "a": "Jollof rice", "b": "Tomato soup"} in stats["shared_tags"], "pairs through captures")
    check(len(stats["themes"]) == 7, "a theme for each notebook that holds notes")
    check(any(t["todo"] == "buy tomatoes" for t in stats["todos"]), "open items of every checklist")
    check(stats["progress"] == [{"done": False, "n": 9}, {"done": True, "n": 8}], "checklist progress: %r" % stats["progress"])
    check({"name": "Dee Novak", "notebook": None} in stats["owners"], "an optional capture keeps a row with nothing")
    check(sum(s["n"] for s in stats["sizes"]) == 14, "every note has a size")
    check("schema notes" in c.ok("GET", "/api/catalogue", keep=False)["text"], "the catalogue")

    # A note's whole life.
    c.refused("POST", "/api/notes", {"body": "no title", "notebook": "work"}, 400, "invalid_request")
    c.refused("POST", "/api/notes", {"title": "No notebook"}, 400, "invalid_request")
    c.refused("POST", "/api/notes", {"title": "Nowhere", "body": "x", "notebook": "no-such-notebook"}, 422, "rejected")
    notebook = c.ok("POST", "/api/notebooks", {"name": "Conformance", "parent": "work"}, expect=201)["row"]
    check(notebook["parent"] == "work" and notebook["created"].startswith((TODAY, YESTERDAY)), "a default time")
    made = c.ok("POST", "/api/notes", {
        "title": "Zanzibar itinerary", "body": "Ferry from Dar, then spice farms and a quiet beach.",
        "notebook": notebook["id"], "tags": ["travel", " "], "checklist": ["book the ferry", "pack"],
    }, expect=201, user="chi")["row"]
    nid = made["id"]
    check(made["author"] == "chi" and made["pinned"] is False and made["words"] == 10, "who wrote it, a default, the words: %r" % made)
    check(made["tags"] == ["travel"] and made["checklist"] == [{"text": "book the ferry", "done": False}, {"text": "pack", "done": False}], "a list and a list of objects")
    check(made["has_vector"] and [h["what"] for h in made["history"]] == ["created"], "made with its vector, and noted")
    check(c.ok("GET", "/api/search?q=spice%20farms%20ferry&k=1")["meaning"][0]["id"] == nid, "found by meaning at once")
    check(c.ok("GET", "/api/search?q=zanzibar")["words"][0]["id"] == nid, "found by its words")
    check(c.ok("GET", "/api/notes?notebook=work")["total"] == 9, "counted under its notebook's parent")

    edited = c.ok("PUT", "/api/notes/" + nid, {"body": "Ferry from Dar es Salaam."})["row"]
    check(edited["title"] == "Zanzibar itinerary" and edited["words"] == 5, "a part changed, the rest kept")
    check(edited["updated"] >= edited["created"], "updated moves")
    c.refused("PUT", "/api/notes/" + nid, {"title": "   "}, 400, "invalid_request")
    c.refused("PUT", "/api/notes/" + nid, {"notebook": "no-such-notebook"}, 422, "rejected")
    check(c.ok("POST", "/api/notes/%s/pin" % nid)["row"]["pinned"] is True, "pinned")
    check(c.ok("GET", "/api/notes?pinned=true")["rows"][0]["id"] == nid, "pinned and newest comes first")
    c.ok("POST", "/api/notes/%s/tags" % nid, {"add": "africa"})
    check(c.ok("POST", "/api/notes/%s/tags" % nid, {"add": "africa"})["row"]["tags"] == ["travel", "africa"], "a tag is there once")
    check(c.ok("POST", "/api/notes/%s/tags" % nid, {"remove": "travel"})["row"]["tags"] == ["africa"], "a tag removed")
    c.refused("POST", "/api/notes/%s/tags" % nid, {}, 400, "invalid_request")
    c.ok("POST", "/api/notes/%s/checklist" % nid, {"add": "buy sunscreen"})
    ticked = c.ok("POST", "/api/notes/%s/checklist" % nid, {"toggle": 2})["row"]["checklist"]
    check([i["done"] for i in ticked] == [False, True, False], "one item of a list ticked: %r" % ticked)
    link = c.ok("POST", "/api/links", {"source": nid, "target": "n08", "kind": "eat"}, expect=201)["row"]
    c.refused("POST", "/api/links", {"source": nid, "target": nid}, 400, "invalid_request")
    c.refused("POST", "/api/links", {"source": nid, "target": "no-such-note"}, 422, "rejected")
    check([(g["id"], g["depth"]) for g in c.ok("GET", "/api/notes/%s/graph" % nid)["rows"]] == [("n08", 1), ("n10", 2)], "its links walked")
    check(c.ok("GET", "/api/notes/n08")["row"]["backlinks"][-1]["note"] == nid, "seen from the other end")
    history = [h["what"] for h in c.ok("GET", "/api/notes/" + nid)["row"]["history"]]
    check(history[0] == "linked to n08" and history[-1] == "edited" and len(history) == 8, "the last eight things done to it, newest first: %r" % history)

    # Writes from many callers at once lose nothing that was acknowledged.
    answers = []
    def tag(name):
        answers.append((name, c.call("POST", "/api/notes/%s/tags" % nid, {"add": name}, keep=False)[0]))
    threads = [threading.Thread(target=tag, args=("t%d" % n,)) for n in range(6)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    kept = set(c.ok("GET", "/api/notes/" + nid, keep=False)["row"]["tags"])
    check(all(status in (200, 409) for _, status in answers), "a write is done or refused as a conflict: %r" % answers)
    check({name for name, status in answers if status == 200} <= kept, "an acknowledged tag was lost: %r kept %r" % (answers, kept))
    check(sum(status == 200 for _, status in answers) >= 1, "at least one of six writers got through")

    # What the schema will not allow, and what follows a delete.
    c.refused("DELETE", "/api/notebooks/" + notebook["id"], None, 422, "rejected")
    c.ok("DELETE", "/api/links/" + link["id"])
    c.refused("DELETE", "/api/links/" + link["id"], None, 404, "not_found")
    c.ok("POST", "/api/links", {"source": nid, "target": "n01", "kind": "to be swept away"}, expect=201)
    check(c.ok("DELETE", "/api/notes/" + nid)["deleted"] == nid, "deleted")
    c.refused("GET", "/api/notes/" + nid, None, 404, "not_found")
    c.refused("PUT", "/api/notes/" + nid, {"title": "gone"}, 404, "not_found")
    c.refused("POST", "/api/notes/%s/pin" % nid, None, 404, "not_found")
    check([l["note"] for l in c.ok("GET", "/api/notes/n01")["row"]["backlinks"]] == ["n05", "n07"], "its links went with it")
    feed = c.ok("GET", "/api/activity?limit=3", keep=False)["rows"]
    check(feed[0]["what"] == "deleted Zanzibar itinerary" and feed[0]["note"] is None, "what happened outlives the note: %r" % feed[0])
    c.ok("DELETE", "/api/notebooks/" + notebook["id"])
    c.refused("DELETE", "/api/notebooks/" + notebook["id"], None, 404, "not_found")
    check(c.ok("GET", "/api/notes")["total"] == 14, "as it was found")

    # The console: what a person types is checked, only read, and bounded.
    check(c.ok("POST", "/api/console/check", {"query": "notes.where { .pinned }.count()"})["ok"] is True, "a good query")
    bad = c.ok("POST", "/api/console/check", {"query": "notes.where { .titel == \"x\" }"})
    check(bad["ok"] is False and bad["problem"]["suggestion"] == "title", "a slip, and what was meant")
    check(c.ok("POST", "/api/console/run", {"query": "notebooks.where { .parent is null }.sort { .name }.select { name }"})["rows"] == [{"name": "Personal"}, {"name": "Work"}], "a query run")
    c.refused("POST", "/api/console/run", {"query": "notes.delete()"}, 403, "read_only")
    c.refused("POST", "/api/console/run", {"query": "notes { a in notes  b in notes  c in notes  select { id } }"}, 422, "over_budget")
    c.refused("POST", "/api/console/run", {"query": "notes.where { .pinned = true }"}, 400, "parse_error")
    c.refused("POST", "/api/console/run", {"query": ""}, 400, "invalid_request")
    check("plan" in c.ok("POST", "/api/console/explain", {"query": "notes.where { .pinned }.limit(2)"}, keep=False)["rows"][0], "a plan")
    check(c.ok("POST", "/api/backup")["name"].startswith("backup-"), "a backup taken")

    # Mistakes a client can make.
    c.refused("GET", "/api/no-such-thing", None, 404, "not_found")
    c.refused("POST", "/api/notes", None, 400, "invalid_request", raw=b"{not json")
    c.refused("POST", "/api/notes", None, 400, "invalid_request", raw=b"[1, 2]")
    return vectors


def main(bases):
    results = []
    for base in bases:
        client = Client(base)
        try:
            vectors = scenario(client)
            name = client.call("GET", "/api/health", keep=False)[1]["backend"]
            print("%-8s %s: %d answers, all as they should be" % (name, base, len(client.said)))
            results.append((name, client.said, vectors))
        except Failed as failed:
            print("FAILED   %s: %s" % (base, failed))
            return 1
    first_name, first_said, first_vectors = results[0]
    different = 0
    for name, said, vectors in results[1:]:
        for (step, status, answer), (_, other_status, other) in zip(first_said, said):
            if (status, answer) != (other_status, other):
                different += 1
                print("DIFFERS  %s: %s gave %d %s\n         %s gave %d %s" % (
                    step, first_name, status, json.dumps(answer, sort_keys=True)[:300], name, other_status, json.dumps(other, sort_keys=True)[:300]))
        if len(said) != len(first_said):
            different += 1
            print("DIFFERS  %s gave %d answers and %s %d" % (first_name, len(first_said), name, len(said)))
        for at, (mine, theirs) in enumerate(zip(first_vectors, vectors)):
            same = (mine is None) == (theirs is None) and (mine is None or all(abs(a - b) < 1e-6 for a, b in zip(mine, theirs)))
            if not same:
                different += 1
                print("DIFFERS  embedding %d: %s and %s do not agree" % (at, first_name, name))
    if len(results) > 1:
        print("%d backends compared answer by answer: %s" % (len(results), "all the same" if different == 0 else "%d differences" % different))
    return 1 if different else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:] or ["http://127.0.0.1:8711"]))
