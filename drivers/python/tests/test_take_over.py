"""Following the writer through a take-over, with real servers.

A writer and a standby share a directory that stands for the object
store. The writer is stopped, the standby takes the database over, and
the client is expected to find it and lose nothing it was told was
written."""

from __future__ import annotations

import time
import unittest

from owl_client import Client, OwlError, OwlUnreachable

from .server import TOKEN, Pair

SCHEMA = "schema notes { id: String, n: Integer }"


class TakingOver(unittest.TestCase):
    def client(self, pair: Pair, **options: object) -> Client:
        db = Client(pair.writer, TOKEN, timeout=3, servers=[pair.standby], **options)
        self.addCleanup(db.close)
        return db

    def test_writes_go_on_after_the_writer_dies(self):
        pair = Pair(self)
        db = self.client(pair)
        db.script(SCHEMA)
        written = []
        for n in range(20):
            written += db.insert("notes", [{"id": "n%d" % n, "n": n}])

        pair.stop()
        # Until the standby has taken over there is no writer to find, and
        # the client says so. After it, the same call lands on the new one.
        deadline, refused = time.monotonic() + 30, 0
        while True:
            try:
                written += db.insert("notes", [{"id": "n20", "n": 20}])
                break
            except OwlUnreachable:
                refused += 1
                self.assertLess(time.monotonic(), deadline, "no writer was found in 30 seconds")
                time.sleep(0.2)
        self.assertEqual(db.url, pair.standby)
        for n in range(21, 40):
            written += db.insert("notes", [{"id": "n%d" % n, "n": n}])

        rows = db.query("notes.sort{n}")
        self.assertEqual([row["n"] for row in rows], list(range(40)))
        self.assertEqual(sorted(row["id"] for row in rows), sorted(written))

    def test_a_writer_that_was_replaced_while_it_slept_sends_the_client_on(self):
        pair = Pair(self)
        db = self.client(pair)
        db.script(SCHEMA)
        db.insert("notes", [{"id": "n0", "n": 0}])

        pair.halt()
        pair.taken_over()
        pair.resume()
        # The old writer is running again and is no longer the writer: it
        # refuses, or has gone. Either way the write is not the caller's
        # to send again.
        db.insert("notes", [{"id": "n1", "n": 1}])
        self.assertEqual(db.url, pair.standby)
        self.assertEqual([row["n"] for row in db.query("notes.sort{n}")], [0, 1])

    def test_a_transaction_is_run_again_on_the_new_writer(self):
        pair = Pair(self)
        db = self.client(pair)
        db.script(SCHEMA)
        pair.halt()
        pair.taken_over()
        pair.resume()

        runs = []

        def work(transaction) -> None:
            runs.append(1)
            transaction.insert("notes", [{"id": "n7", "n": 7}])

        db.transaction(work)
        self.assertEqual(db.url, pair.standby)
        self.assertEqual([row["n"] for row in db.query("notes")], [7])

    def test_a_client_told_not_to_follow_stays_where_it_is(self):
        pair = Pair(self)
        db = self.client(pair, follow_writer=False)
        db.script(SCHEMA)
        pair.stop()
        pair.taken_over()
        with self.assertRaises(OwlError):
            db.insert("notes", [{"id": "n1", "n": 1}])
        self.assertEqual(db.url, pair.writer)
        self.assertTrue(db.find_writer())
        self.assertEqual(db.url, pair.standby)
        self.assertEqual(db.insert("notes", [{"id": "n1", "n": 1}]).__len__(), 1)

    def test_a_database_of_many_is_read_on_the_standby_and_followed_to_it(self):
        pair = Pair(self)
        db = self.client(pair, database="acme")
        db.create_database("acme")
        db.script(SCHEMA)
        for n in range(10):
            db.insert("notes", [{"id": "n%d" % n, "n": n}])

        # The standby serves the database for reading while it stands by.
        reading = Client(pair.standby, TOKEN, timeout=3, database="acme", follow_writer=False)
        self.addCleanup(reading.close)
        deadline = time.monotonic() + 15
        while len(reading.query("notes")) < 10:
            self.assertLess(time.monotonic(), deadline, "the standby did not catch up in 15 seconds")
            time.sleep(0.1)
        with self.assertRaises(OwlError) as refused:
            reading.insert("notes", [{"id": "mine", "n": 0}])
        self.assertEqual(refused.exception.code, "read_only")

        pair.stop()
        deadline = time.monotonic() + 30
        while True:
            try:
                db.insert("notes", [{"id": "n10", "n": 10}])
                break
            except OwlUnreachable:
                self.assertLess(time.monotonic(), deadline, "no writer was found in 30 seconds")
                time.sleep(0.2)
        self.assertEqual(db.url, pair.standby)
        self.assertEqual([row["n"] for row in db.query("notes.sort{n}")], list(range(11)))
