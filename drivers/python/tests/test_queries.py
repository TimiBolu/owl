import tempfile
import unittest
from pathlib import Path

from owl_client import UnknownQuery, load_queries, parse_queries

TEXT = """-- A file of queries.
-- Before the first name, nothing counts.
orders.count()

-- name: second_in_alphabet
-- What it is for.
orders
  .where { .id == $id }

-- name:   first_in_alphabet
customers.count()
-- name: empty
"""


class NamedQueries(unittest.TestCase):
    def test_queries_run_from_their_name_to_the_next(self):
        queries = parse_queries(TEXT)
        self.assertEqual(queries["second_in_alphabet"], "orders\n  .where { .id == $id }")
        self.assertEqual(queries["first_in_alphabet"], "customers.count()")
        self.assertEqual(queries["empty"], "")

    def test_names_come_in_the_order_of_the_file(self):
        queries = parse_queries(TEXT)
        self.assertEqual(queries.names, ["second_in_alphabet", "first_in_alphabet", "empty"])
        self.assertEqual(list(queries), queries.names)
        self.assertEqual(len(queries), 3)
        self.assertIn("empty", queries)

    def test_an_unknown_name_is_an_error(self):
        queries = parse_queries(TEXT)
        with self.assertRaises(UnknownQuery) as raised:
            queries["nope"]
        self.assertEqual(str(raised.exception), "there is no query named nope")
        self.assertIsInstance(raised.exception, KeyError)

    def test_a_name_given_twice_is_refused(self):
        with self.assertRaises(ValueError):
            parse_queries("-- name: a\nx\n-- name: a\ny\n")

    def test_a_file_is_read(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "queries.oql"
            path.write_text("-- name: café\nnotes.where { .title == \"déjà\" }\n", encoding="utf-8")
            self.assertEqual(load_queries(path)["café"], 'notes.where { .title == "déjà" }')

    def test_the_notes_app_queries_load(self):
        path = Path(__file__).resolve().parents[3] / "apps" / "notes" / "queries.oql"
        if not path.is_file():
            self.skipTest("the notes app is not here")
        queries = load_queries(path)
        self.assertEqual(queries.names[0], "users")
        self.assertNotIn("--", queries["users"])
        self.assertTrue(all(queries[name] for name in queries))


if __name__ == "__main__":
    unittest.main()
