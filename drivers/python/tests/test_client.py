import threading
import time
import unittest

from owl_client import Client, OwlError, OwlUnreachable

from .server import TOKEN, ServerCase, free_address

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
        self.assertEqual(len(self.db._pool._idle), 1)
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
        self.assertLessEqual(len(patient._pool._idle), workers)

    def test_an_abandoned_transaction_is_rolled_back_by_the_server(self):
        tx = self.db.begin()
        tx.query('orders.where { .id == "o1" }.delete')
        time.sleep(1.8)  # The server was started with a one second idle limit.
        with self.assertRaises(OwlError) as raised:
            tx.commit()
        self.assertEqual(raised.exception.code, "no_such_transaction")
        self.assertEqual(self.count("orders"), 2)


if __name__ == "__main__":
    unittest.main()
