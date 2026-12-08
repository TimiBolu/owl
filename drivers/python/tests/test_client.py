import threading
import time
import unittest

from owl_client import Client, OwlError, OwlUnreachable

from .server import TOKEN, LossyProxy, ServerCase, free_address

SHOP = """
    schema customers { id: String, name: String, email: String unique }
    schema orders {
      id: String,
      customer: Ref(customers),
      total: Float,
      stock: Integer = 0,
      placed: DateTime,
      items: List({ sku: String, qty: Integer }),
      note: Optional(String)
    }
"""


class Shop(ServerCase):
    SCHEMA = SHOP

    def setUp(self) -> None:
        super().setUp()
        ids = self.db.insert("customers", [
            {"id": "c1", "name": "Ada", "email": "ada@x.org"},
            {"id": "c2", "name": "Bo", "email": "bo@x.org"},
        ])
        self.assertEqual(ids, ["c1", "c2"])
        ids = self.db.insert("orders", [
            {"id": "o1", "customer": "c1", "total": 12.5, "stock": 10, "placed": "2026-01-05T10:00:00Z", "items": [{"sku": "a", "qty": 2}]},
            {"id": "o2", "customer": "c2", "total": 40.0, "stock": 10, "placed": "2026-02-01T00:00:00Z", "items": [], "note": "gift"},
        ])
        self.assertEqual(ids, ["o1", "o2"])

    def client(self, url: str | None = None, token: str | None = TOKEN, **options) -> Client:
        """Another client, closed when the test ends."""
        client = Client(url or self.url, token, **options)
        self.addCleanup(client.close)
        return client

    def count(self, collection: str = "customers") -> int:
        return self.db.query(collection + ".count()")[0]["count"]

    def total(self, order: str) -> float:
        return self.db.query("orders.where { .id == $id }.select { total }", {"id": order})[0]["total"]


class Requests(Shop):
    def test_health_needs_no_token(self):
        answer = self.client(token=None).health()
        self.assertEqual(answer["status"], "ok")
        self.assertIn("version", answer)

    def test_rows_and_their_values(self):
        rows = self.db.query(
            "orders.sort { .id.asc }.select { id, who: .customer.name, stock, total, lines: .items.count(), note, placed, items }")
        self.assertEqual(len(rows), 2)
        first, second = rows
        self.assertEqual((first["who"], first["stock"], first["total"], second["lines"]), ("Ada", 10, 12.5, 0))
        self.assertIsInstance(first["stock"], int)
        self.assertIsInstance(first["total"], float)
        self.assertIsNone(first["note"])
        self.assertEqual(second["note"], "gift")
        self.assertTrue(first["placed"].startswith("2026-01-05T10:00:00"))
        self.assertEqual(first["items"], [{"sku": "a", "qty": 2}])

        rows = self.db.query("orders.where { .total >= $least }.sort { .id.asc }", {"least": 20})
        self.assertEqual([row["id"] for row in rows], ["o2"])
        self.assertEqual(rows[0]["customer"], "c2")

    def test_fields_keep_the_order_asked_for(self):
        rows = self.db.query("orders.sort { .id.asc }.select { total, id, customer, a: .stock }")
        self.assertEqual(list(rows[0]), ["total", "id", "customer", "a"])

    def test_parameters_are_never_query_text(self):
        hostile = 'x" } .delete //'
        self.assertEqual(self.db.query("customers.where { .name == $name }.count()", {"name": hostile})[0]["count"], 0)
        self.db.query("customers.where { .id == $id }.update { name: $name }", {"id": "c1", "name": hostile})
        rows = self.db.query("customers.sort { .id.asc }.select { name }")
        self.assertEqual([row["name"] for row in rows], [hostile, "Bo"])

    def test_text_outside_ascii_goes_both_ways(self):
        self.db.query("customers.where { .id == $id }.update { name: $name }", {"id": "c2", "name": "Zoë 北京"})
        self.assertEqual(self.db.query('customers.where { .id == "c2" }.select { name }'), [{"name": "Zoë 北京"}])

    def test_failures_carry_the_server_s_account(self):
        cases = [
            ("parse", lambda: self.db.query("orders.where {"), 400, "parse_error"),
            ("unknown field", lambda: self.db.query("orders.select { nope }"), 422, "rejected"),
            ("missing parameter", lambda: self.db.query("orders.where { .id == $id }"), 400, "invalid_request"),
            ("duplicate id", lambda: self.db.insert("customers", [{"id": "c1", "name": "Dup", "email": "d@x.org"}]), 422, "rejected"),
            ("dangling reference", lambda: self.db.insert("orders", [
                {"id": "o9", "customer": "nobody", "total": 1.0, "placed": "2026-01-01", "items": []}]), 422, "rejected"),
            ("bad token", lambda: self.client(token="wrong").script("schema x { id: String }"), 401, "unauthorized"),
            ("bad script", lambda: self.db.script("schema {"), 400, "parse_error"),
        ]
        for name, run, status, code in cases:
            with self.subTest(name):
                with self.assertRaises(OwlError) as raised:
                    run()
                error = raised.exception
                self.assertEqual((error.status, error.code), (status, code))
                self.assertTrue(error.message)
                self.assertFalse(error.is_conflict)
                self.assertNotIsInstance(error, OwlUnreachable)

        # A batch with one bad document inserts none of it.
        with self.assertRaises(OwlError):
            self.db.insert("customers", [
                {"id": "c7", "name": "Fine", "email": "f@x.org"},
                {"id": "c8", "name": "Clash", "email": "ada@x.org"},
            ])
        self.assertEqual(self.count(), 2)

    def test_a_statement_s_failure_comes_with_its_problem(self):
        with self.assertRaises(OwlError) as raised:
            self.db.query("orders.where { .totl > 1 }")
        problem = raised.exception.problem
        self.assertIsInstance(problem, dict)
        self.assertEqual(problem.get("suggestion"), "total")

    def test_options_bound_a_query(self):
        with self.assertRaises(OwlError) as raised:
            self.db.query("orders.delete()", read_only=True)
        self.assertEqual((raised.exception.status, raised.exception.code), (403, "read_only"))
        self.assertEqual(self.count("orders"), 2)

        with self.assertRaises(OwlError) as raised:
            self.db.query("orders { a in orders  b in orders  select { id } }", max_rows=1)
        self.assertEqual(raised.exception.code, "over_budget")

        self.assertEqual(len(self.db.query("orders", read_only=True, max_ms=2000, max_rows=5000)), 2)

    def test_check_says_without_running(self):
        good = self.db.check("orders.where { .id == $id }.delete()")
        self.assertTrue(good["ok"])
        self.assertEqual(good["collection"], "orders")
        self.assertTrue(good["writes"])
        self.assertEqual(self.count("orders"), 2)

        bad = self.db.check("orders.where { .totl > 1 }")
        self.assertFalse(bad["ok"])
        self.assertEqual(bad["problem"]["suggestion"], "total")

    def test_catalogue_and_backup(self):
        catalogue = self.db.catalogue()
        self.assertIn("schema orders", catalogue["text"])
        backup = self.db.backup()
        self.assertTrue(backup["name"].startswith("backup-"))
        self.assertGreater(backup["bytes"], 0)

    def test_a_server_that_is_not_there(self):
        nowhere = "http://" + free_address()
        with self.assertRaises(OwlUnreachable) as raised:
            self.client(nowhere, timeout=2).query("orders")
        error = raised.exception
        self.assertEqual((error.status, error.code), (0, "owl_unreachable"))
        self.assertIn(nowhere, error.message)
        self.assertIsInstance(error, OwlError)

    def test_connections_are_kept_and_reused(self):
        for _ in range(20):
            self.db.query("customers.count()")
        self.assertEqual(len(self.db._place.pool._idle), 1)
        # After a close the client opens a new connection when asked.
        self.db.close()
        self.assertEqual(self.count(), 2)

    def test_an_address_that_is_not_http_is_refused(self):
        with self.assertRaises(ValueError):
            Client("127.0.0.1:7878")


class Transactions(Shop):
    def test_a_transaction_commits_or_leaves_nothing(self):
        def add(tx):
            tx.insert("customers", [{"id": "c3", "name": "Cy", "email": "cy@x.org"}])
            inside = tx.query("customers.count()")[0]["count"]
            self.assertEqual((inside, self.count()), (3, 2))
            tx.query('orders.where { .id == "o1" }.update { total: 99.0 }')
            return "done"

        self.assertEqual(self.db.transaction(add), "done")
        self.assertEqual(self.count(), 3)
        self.assertEqual(self.total("o1"), 99.0)

        class ChangedMyMind(Exception):
            pass

        def remove(tx):
            tx.query('customers.where { .id == "c3" }.delete')
            raise ChangedMyMind()

        with self.assertRaises(ChangedMyMind):
            self.db.transaction(remove)
        self.assertEqual(self.count(), 3)

    def test_a_transaction_held_by_hand(self):
        tx = self.db.begin()
        try:
            tx.query('customers.where { .id == "c2" }.update { name: "Bob" }')
            tx.commit()
        finally:
            tx.rollback()  # Harmless after a commit.
        with self.assertRaises(RuntimeError):
            tx.commit()
        self.assertEqual(self.db.query('customers.where { .id == "c2" }.select { name }'), [{"name": "Bob"}])

        tx = self.db.begin()
        tx.query('orders.where { .id == "o2" }.delete')
        tx.rollback()
        tx.rollback()
        self.assertEqual(self.count("orders"), 2)

    def test_a_conflict_is_reported(self):
        first, second = self.db.begin(), self.db.begin()
        for tx in (first, second):
            tx.query('orders.where { .id == "o1" }.update { total: .total + 1 }')
        first.commit()
        with self.assertRaises(OwlError) as raised:
            second.commit()
        self.assertTrue(raised.exception.is_conflict)
        self.assertEqual((raised.exception.status, raised.exception.code), (409, "conflict"))
        self.assertEqual(self.total("o1"), 13.5)

    def test_work_that_loses_is_run_again(self):
        runs = []

        def work(tx):
            runs.append(1)
            seen = tx.query('orders.where { .id == "o2" }.select { total }')[0]["total"]
            if len(runs) == 1:
                # Someone else gets in first.
                self.db.query('orders.where { .id == "o2" }.update { total: 500.0 }')
            tx.query('orders.where { .id == "o2" }.update { total: $total }', {"total": seen + 1})
            return len(runs)

        self.assertEqual(self.db.transaction(work), 2)
        self.assertEqual(self.total("o2"), 501.0)

    def test_the_conflict_is_raised_after_the_attempts(self):
        for attempts in (1, 3):
            with self.subTest(attempts=attempts):
                runs = []

                def always_loses(tx):
                    runs.append(1)
                    self.db.query('orders.where { .id == "o2" }.update { total: 1.0 }')
                    tx.query('orders.where { .id == "o2" }.update { total: 2.0 }')

                client = self.client(transaction_attempts=attempts)
                with self.assertRaises(OwlError) as raised:
                    client.transaction(always_loses)
                self.assertTrue(raised.exception.is_conflict)
                self.assertEqual(len(runs), attempts)
                self.assertEqual(self.total("o2"), 1.0)

    def test_the_default_is_three_attempts(self):
        self.assertEqual(self.db.transaction_attempts, 3)
        with self.assertRaises(ValueError):
            Client(self.url, TOKEN, transaction_attempts=0)

    def test_many_threads_lose_nothing(self):
        workers, each = 12, 10
        patient = self.client(transaction_attempts=1000)
        taken, failures, lock = [], [], threading.Lock()

        def transfer(tx):
            both = tx.query("orders.sort { .id.asc }.select { id, total }")
            tx.query('orders.where { .id == "o1" }.update { total: $t }', {"t": both[0]["total"] - 1})
            tx.query('orders.where { .id == "o2" }.update { total: $t }', {"t": both[1]["total"] + 1})

        def worker():
            try:
                for _ in range(each):
                    # One statement: take one from stock if any is left.
                    rows = self.db.query('orders.where { .id == "o1" && .stock > 0 }.update { stock: .stock - 1 }')
                    with lock:
                        taken.extend(rows)
                    # Read two rows, write two rows.
                    patient.transaction(transfer)
            except Exception as error:  # noqa: BLE001 - reported below
                failures.append(error)

        threads = [threading.Thread(target=worker) for _ in range(workers)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        self.assertEqual(failures, [])
        moved = float(workers * each)
        rows = self.db.query("orders.sort { .id.asc }.select { stock, total }")
        self.assertEqual(len(taken), 10)
        self.assertEqual(rows, [{"stock": 0, "total": 12.5 - moved}, {"stock": 10, "total": 40 + moved}])
        self.assertLessEqual(len(patient._place.pool._idle), workers)

    def test_an_abandoned_transaction_is_rolled_back_by_the_server(self):
        tx = self.db.begin()
        tx.query('orders.where { .id == "o1" }.delete')
        time.sleep(1.8)  # The server was started with a one second idle limit.
        with self.assertRaises(OwlError) as raised:
            tx.commit()
        self.assertEqual(raised.exception.code, "no_such_transaction")
        self.assertEqual(self.count("orders"), 2)


class CommitNumbers(Shop):
    def test_the_last_commit_number_is_remembered(self):
        fresh = self.client()
        self.assertEqual(fresh.last_lsn, 0)
        with self.assertRaises(AttributeError):
            fresh.last_lsn = 5

        rows = fresh.query('orders.where { .id == "o1" }.update { stock: .stock - 1 }')
        self.assertEqual(len(rows), 1)
        after_write = fresh.last_lsn
        self.assertGreater(after_write, 0)

        self.assertEqual(fresh.insert("customers", [{"id": "c3", "name": "Cy", "email": "cy@x.org"}]), ["c3"])
        after_insert = fresh.last_lsn
        self.assertGreater(after_insert, after_write)

        tx = fresh.begin()
        tx.query('orders.where { .id == "o1" }.update { total: 1.0 }')
        tx.insert("customers", [{"id": "c4", "name": "Di", "email": "di@x.org"}])
        self.assertEqual(fresh.last_lsn, after_insert)
        self.assertIsNone(tx.commit())
        self.assertGreater(fresh.last_lsn, after_insert)

        # A read gives the number too, and it never goes back.
        reader = self.client()
        reader.query("orders.count()", read_only=True)
        self.assertEqual(reader.last_lsn, fresh.last_lsn)

    def test_a_query_can_ask_for_a_commit(self):
        self.db.query('orders.where { .id == "o1" }.update { stock: 3 }')
        written = self.db.last_lsn
        reader = self.client()
        rows = reader.query('orders.where { .id == "o1" }.select { stock }', read_only=True, min_lsn=written)
        self.assertEqual(rows, [{"stock": 3}])

        with self.assertRaises(OwlError) as raised:
            reader.query("orders.count()", read_only=True, min_lsn=written + 1)
        error = raised.exception
        self.assertTrue(error.is_stale)
        self.assertFalse(error.is_conflict)
        self.assertEqual((error.status, error.code), (503, "stale_replica"))

        # Inside a transaction it is asked the same way.
        tx = reader.begin()
        self.assertEqual(tx.query("orders.count()", min_lsn=written), [{"count": 2}])
        with self.assertRaises(OwlError) as raised:
            tx.query("orders.count()", min_lsn=written + 1)
        self.assertTrue(raised.exception.is_stale)
        tx.rollback()


class SafeRetries(Shop):
    """Writes sent through a proxy that loses answers."""

    def setUp(self) -> None:
        super().setUp()
        self.proxy = LossyProxy(self.url)
        self.addCleanup(self.proxy.close)
        self.lossy = self.client(self.proxy.url)

    def sent(self, ending: str) -> list[str | None]:
        """The keys of the requests sent to paths with this ending, in order."""
        return [key for _, path, key in self.proxy.requests if path.endswith(ending)]

    def test_a_write_whose_answer_is_lost_is_applied_once(self):
        self.proxy.lose("/v1/query")
        rows = self.lossy.query('orders.where { .id == "o1" }.update { stock: .stock - 1 }')
        self.assertEqual(len(rows), 1)
        self.assertEqual(self.db.query('orders.where { .id == "o1" }.select { stock }'), [{"stock": 9}])
        first, second = self.sent("/v1/query")
        self.assertTrue(first)
        self.assertEqual(first, second)

        self.proxy.lose("/v1/insert", times=2)
        ids = self.lossy.insert("customers", [{"id": "c3", "name": "Cy", "email": "cy@x.org"}])
        self.assertEqual(ids, ["c3"])
        self.assertEqual(self.count(), 3)
        keys = self.sent("/v1/insert")
        self.assertEqual(len(keys), 3)
        self.assertEqual(len(set(keys)), 1)
        self.assertNotEqual(keys[0], first)

    def test_a_write_whose_answer_comes_too_late_is_applied_once(self):
        # The client waits 0.4 s for an answer, and the first is kept back for 2 s.
        hasty = self.client(self.proxy.url, timeout=0.4)
        self.proxy.delay("/v1/query", 2.0)
        began = time.monotonic()
        rows = hasty.query('orders.where { .id == "o1" }.update { stock: .stock - 1 }.select { id, stock }')
        took = time.monotonic() - began
        # It gave up on the first answer and did not wait for it to come.
        self.assertGreaterEqual(took, 0.4)
        self.assertLess(took, 2.0)
        # Sent twice with one key, and carried out once: the second answer
        # is the server's answer to the first.
        self.assertEqual(rows, [{"id": "o1", "stock": 9}])
        self.assertEqual(self.db.query('orders.where { .id == "o1" }.select { stock }'), [{"stock": 9}])
        first, second = self.sent("/v1/query")
        self.assertTrue(first)
        self.assertEqual(first, second)

        # With no retries the timeout is the caller's to deal with, and the
        # write was still made, once.
        self.proxy.requests.clear()
        self.proxy.delay("/v1/query", 2.0)
        with self.assertRaises(OwlUnreachable):
            self.client(self.proxy.url, timeout=0.4, write_retries=0).query('orders.where { .id == "o1" }.update { stock: .stock - 1 }')
        self.assertEqual(len(self.sent("/v1/query")), 1)
        self.assertEqual(self.db.query('orders.where { .id == "o1" }.select { stock }'), [{"stock": 8}])

    def test_a_commit_whose_answer_is_lost_is_made_once(self):
        self.proxy.lose("/commit")
        self.lossy.transaction(lambda tx: tx.query('orders.where { .id == "o1" }.update { total: .total + 1 }'))
        self.assertEqual(self.total("o1"), 13.5)
        first, second = self.sent("/commit")
        self.assertTrue(first)
        self.assertEqual(first, second)

    def test_the_failure_is_raised_when_retries_run_out_or_are_off(self):
        for retries in (0, 2):
            with self.subTest(retries=retries):
                self.proxy.requests.clear()
                self.proxy.lose("/v1/query", times=5)
                client = self.client(self.proxy.url, write_retries=retries)
                before = self.total("o2")
                with self.assertRaises(OwlUnreachable):
                    client.query('orders.where { .id == "o2" }.update { total: .total + 1 }')
                self.assertEqual(len(self.sent("/v1/query")), retries + 1)
                self.assertEqual(self.total("o2"), before + 1)
        self.assertEqual(self.db.write_retries, 2)
        with self.assertRaises(ValueError):
            Client(self.url, TOKEN, write_retries=-1)

    def test_an_answer_is_never_sent_for_again(self):
        with self.assertRaises(OwlError) as raised:
            self.lossy.insert("customers", [{"id": "c1", "name": "Dup", "email": "d@x.org"}])
        self.assertEqual((raised.exception.status, raised.exception.code), (422, "rejected"))
        self.assertFalse(raised.exception.resent)
        self.assertEqual(len(self.sent("/v1/insert")), 1)

    def test_a_commit_sent_again_and_not_made_is_run_again(self):
        # The proxy rolls the transaction back where the commit should have
        # been, and loses the answer.
        self.proxy.lose("/commit", instead="/rollback")
        runs = []

        def work(tx):
            runs.append(1)
            tx.query('orders.where { .id == "o1" }.update { total: .total + 1 }')

        self.lossy.transaction(work)
        self.assertEqual(len(runs), 2)
        self.assertEqual(self.total("o1"), 13.5)
        self.assertEqual(len(self.sent("/commit")), 3)

        # It counts as an attempt.
        del runs[:]
        self.proxy.lose("/commit", instead="/rollback")
        with self.assertRaises(OwlError) as raised:
            self.client(self.proxy.url, transaction_attempts=1).transaction(work)
        self.assertEqual((raised.exception.status, raised.exception.code), (404, "no_such_transaction"))
        self.assertEqual(len(runs), 1)

        # A commit by hand raises the server's answer.
        self.proxy.lose("/commit", instead="/rollback")
        tx = self.lossy.begin()
        tx.query('orders.where { .id == "o1" }.update { total: .total + 1 }')
        with self.assertRaises(OwlError) as raised:
            tx.commit()
        self.assertEqual(raised.exception.code, "no_such_transaction")
        self.assertTrue(raised.exception.resent)
        self.assertNotIsInstance(raised.exception, OwlUnreachable)
        self.assertEqual(self.total("o1"), 13.5)

    def test_a_transaction_that_was_never_there_is_not_run_again(self):
        runs = []

        def work(tx):
            runs.append(1)
            time.sleep(1.8)  # The server rolls it back after one idle second.

        with self.assertRaises(OwlError) as raised:
            self.lossy.transaction(work)
        self.assertEqual(raised.exception.code, "no_such_transaction")
        self.assertEqual(len(runs), 1)

    def test_only_what_is_safe_to_send_again_has_a_key(self):
        def work(tx):
            tx.query('orders.where { .id == "o1" }.update { total: 1.0 }')
            tx.insert("customers", [{"id": "c3", "name": "Cy", "email": "cy@x.org"}])

        self.lossy.transaction(work)
        tx = self.lossy.begin()
        tx.rollback()
        self.lossy.script("schema notes { id: String }")
        self.lossy.check("orders")
        self.lossy.health()
        self.assertEqual(len(self.proxy.requests), 9)
        for _, path, key in self.proxy.requests:
            self.assertEqual(key is not None, path.endswith("/commit"), path)

        self.lossy.query("orders.count()")
        self.lossy.insert("customers", [{"id": "c4", "name": "Di", "email": "di@x.org"}])
        keys = [key for _, _, key in self.proxy.requests if key]
        self.assertEqual(len(keys), 3)
        self.assertEqual(len(set(keys)), 3)
        for key in keys:
            self.assertRegex(key, r"^[0-9a-f]{32}$")

    def test_a_read_marked_read_only_is_sent_once(self):
        self.assertEqual(self.lossy.query("orders.count()", read_only=True), [{"count": 2}])
        self.lossy.query("orders.count()")
        marked, plain = self.sent("/v1/query")
        self.assertIsNone(marked)
        self.assertTrue(plain)

        self.proxy.requests.clear()
        self.proxy.lose("/v1/query")
        with self.assertRaises(OwlUnreachable):
            self.lossy.query("orders.count()", read_only=True)
        self.assertEqual(self.sent("/v1/query"), [None])

        # Asking for a commit is refused once, with no second request.
        self.proxy.requests.clear()
        with self.assertRaises(OwlError) as raised:
            self.lossy.query("orders.count()", min_lsn=self.lossy.last_lsn + 1)
        self.assertTrue(raised.exception.is_stale)
        self.assertEqual(len(self.sent("/v1/query")), 1)

    def test_a_statement_in_a_transaction_is_not_sent_again(self):
        self.proxy.lose("/v1/query")
        tx = self.lossy.begin()
        with self.assertRaises(OwlUnreachable):
            tx.query('orders.where { .id == "o1" }.update { total: 1.0 }')
        tx.rollback()
        self.assertEqual(len(self.sent("/v1/query")), 1)
        self.proxy.lose("/v1/script")
        with self.assertRaises(OwlUnreachable):
            self.lossy.script("schema notes { id: String }")
        self.assertEqual(len(self.sent("/v1/script")), 1)


if __name__ == "__main__":
    unittest.main()
