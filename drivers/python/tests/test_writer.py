"""Following the writer of a database kept in an object store.

The servers here are stand-ins that answer as an owl-server does: one that
was the writer and refuses, one that only knows who the writer is, and the
writer itself."""

from __future__ import annotations

import http.server
import json
import threading
import unittest

from owl_client import Client, OwlError, OwlUnreachable

from .server import free_address


class StandIn:
    """Answers each request with what `answers` holds for its method and
    path, as (status, body), and keeps the requests it saw."""

    def __init__(self, answers: dict[tuple[str, str], tuple[int, dict]]) -> None:
        self.answers = answers
        self.requests: list[tuple[str, str]] = []
        stand_in = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                self.rfile.read(int(self.headers.get("Content-Length", 0)))
                stand_in.requests.append((self.command, self.path))
                status, body = stand_in.answers.get((self.command, self.path), (404, {"error": {"code": "not_found", "message": "nothing here"}}))
                content = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(content)))
                self.end_headers()
                self.wfile.write(content)

            do_POST = do_GET

            def log_message(self, *args: object) -> None:
                pass

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = "http://127.0.0.1:%d" % self._server.server_address[1]
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


LAPSED = (503, {"error": {"code": "lease_lapsed", "message": "this server is no longer the writer"}})


def names(address: str) -> tuple[int, dict]:
    return 200, {"writer": 2, "address": address, "lease_ms": 10000, "beat": 1, "publication": 3, "commit": 7}


class FollowingTheWriter(unittest.TestCase):
    def stand_in(self, answers: dict) -> StandIn:
        server = StandIn(answers)
        self.addCleanup(server.close)
        return server

    def client(self, url: str, **options: object) -> Client:
        db = Client(url, "token", timeout=5, **options)
        self.addCleanup(db.close)
        return db

    def test_a_write_refused_by_the_old_writer_goes_to_the_new_one(self):
        new = self.stand_in({("POST", "/v1/insert"): (200, {"ids": ["a"], "lsn": 8})})
        old = self.stand_in({("POST", "/v1/insert"): LAPSED, ("GET", "/v1/writer"): names(new.url)})
        db = self.client(old.url)
        self.assertEqual(db.insert("notes", [{"id": "a"}]), ["a"])
        self.assertEqual(db.url, new.url)
        # From here on the old server is not asked at all.
        seen = len(old.requests)
        db.insert("notes", [{"id": "a"}])
        self.assertEqual(len(old.requests), seen)

    def test_the_refusal_is_raised_when_nobody_names_another_writer(self):
        old = self.stand_in({("POST", "/v1/insert"): LAPSED})
        old.answers[("GET", "/v1/writer")] = names(old.url)
        db = self.client(old.url)
        with self.assertRaises(OwlError) as raised:
            db.insert("notes", [{"id": "a"}])
        self.assertEqual(raised.exception.code, "lease_lapsed")
        self.assertEqual(db.url, old.url)

    def test_following_can_be_turned_off(self):
        new = self.stand_in({("POST", "/v1/insert"): (200, {"ids": ["a"], "lsn": 8})})
        old = self.stand_in({("POST", "/v1/insert"): LAPSED, ("GET", "/v1/writer"): names(new.url)})
        db = self.client(old.url, follow_writer=False)
        with self.assertRaises(OwlError) as raised:
            db.insert("notes", [{"id": "a"}])
        self.assertEqual(raised.exception.code, "lease_lapsed")
        self.assertEqual(new.requests, [])

    def test_a_statement_in_a_transaction_does_not_move(self):
        new = self.stand_in({})
        old = self.stand_in({
            ("POST", "/v1/transactions"): (200, {"transaction": 4}),
            ("POST", "/v1/query"): LAPSED,
            ("GET", "/v1/writer"): names(new.url),
        })
        db = self.client(old.url)
        tx = db.begin()
        with self.assertRaises(OwlError) as raised:
            tx.query("notes")
        self.assertEqual(raised.exception.code, "lease_lapsed")
        self.assertEqual(new.requests, [])

    def test_when_the_writer_is_gone_another_server_says_who_is(self):
        new = self.stand_in({
            ("POST", "/v1/insert"): (200, {"ids": ["a"], "lsn": 8}),
            ("POST", "/v1/query"): (200, {"rows": [{"id": "a"}]}),
        })
        reader = self.stand_in({("GET", "/v1/writer"): names(new.url)})
        gone = "http://" + free_address()
        db = self.client(gone, servers=[reader.url], write_retries=0)
        # A read writes nothing, so it is asked of the new writer at once.
        self.assertEqual(db.query("notes", read_only=True), [{"id": "a"}])
        self.assertEqual(db.url, new.url)

        # A write with a key goes there too: the key is kept with the
        # write, so the new writer makes it once whether or not the old
        # one did.
        db = self.client(gone, servers=[reader.url], write_retries=0)
        self.assertEqual(db.insert("notes", [{"id": "a"}]), ["a"])
        self.assertEqual(new.requests, [("POST", "/v1/query"), ("POST", "/v1/insert")])

        # A script has no key, and may have been run: it is not sent
        # again. The client has moved, so the next request is.
        db = self.client(gone, servers=[reader.url], write_retries=0)
        with self.assertRaises(OwlUnreachable):
            db.script("schema notes { id: String }")
        self.assertEqual(db.url, new.url)
        self.assertEqual(len(new.requests), 2)

    def test_a_named_database_is_asked_for_under_its_name(self):
        new = self.stand_in({("POST", "/v1/db/shop%201/insert"): (200, {"ids": ["a"], "lsn": 8})})
        old = self.stand_in({
            ("POST", "/v1/db/shop%201/insert"): LAPSED,
            ("GET", "/v1/db/shop%201/writer"): names(new.url),
        })
        db = self.client(old.url, database="shop 1")
        self.assertEqual(db.insert("notes", [{"id": "a"}]), ["a"])
        self.assertEqual(new.requests, [("POST", "/v1/db/shop%201/insert")])


if __name__ == "__main__":
    unittest.main()
