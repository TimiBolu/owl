"""The parts that need no Owl server. The whole backend is held to its
contract by apps/notes/conformance.py."""

import re
import tempfile
import unittest
from pathlib import Path

from owl_client import load_queries

from notes_backend import notesdb
from notes_backend.app import create_app
from notes_backend.config import Settings
from notes_backend.embedding import embed, embed_note
from notes_backend.ids import new_id
from notes_backend.inputs import ChecklistChange, NewNote, NoteChanges, NoteFilters, whole
from notes_backend.routes import service


class Embedding(unittest.TestCase):
    def test_a_vector_is_64_numbers_of_length_one(self):
        vector = embed("Jollof rice with fried plantain")
        self.assertEqual(len(vector), 64)
        self.assertAlmostEqual(sum(x * x for x in vector), 1.0, places=4)
        # Four words count ("with" is dropped), each at its own place.
        self.assertEqual(sorted(set(map(abs, vector))), [0.0, 0.5])

    def test_words_that_carry_nothing_make_no_vector(self):
        self.assertIsNone(embed("of the and"))
        self.assertIsNone(embed(""))
        self.assertIsNone(embed("a b c !"))

    def test_only_ascii_letters_are_lowered(self):
        self.assertEqual(embed("THE Database, and its INDEX!"), embed("database its index"))
        # "é" is not a letter here, so it splits the word around it.
        self.assertEqual(embed("café"), embed("caf"))

    def test_a_note_is_its_title_body_and_tags(self):
        self.assertEqual(embed_note("Soup", "tomato", ["cooking"]), embed("Soup tomato cooking"))


class Ids(unittest.TestCase):
    def test_an_id_is_its_prefix_the_time_and_four_more(self):
        first, second = new_id("nb"), new_id("nb")
        self.assertRegex(first, r"^nb[0-9a-z]{12,}$")
        self.assertNotEqual(first, second)
        self.assertEqual(len(re.sub(r"^nb", "", first)), len(re.sub(r"^nb", "", second)))


class Inputs(unittest.TestCase):
    def test_text_is_trimmed_and_anything_else_is_no_text(self):
        note = NewNote.model_validate({"title": "  A  ", "body": 5, "tags": ["x", " ", 3, " y "], "checklist": "abc"})
        self.assertEqual((note.title, note.body, note.notebook, note.tags, note.checklist), ("A", "", "", ["x", "y"], []))

    def test_an_absent_change_is_not_an_empty_one(self):
        changes = NoteChanges.model_validate({"title": "  "})
        self.assertEqual((changes.title, changes.body), ("", None))

    def test_numbers_fall_back_and_stay_within_bounds(self):
        self.assertEqual(whole("7", 20, 1, 100), 7)
        self.assertEqual(whole("abc", 20, 1, 100), 20)
        self.assertEqual(whole("1000", 20, 1, 100), 100)
        self.assertEqual(whole(None, 3, 1, 10), 3)
        asked = NoteFilters.model_validate({"limit": "0", "offset": "x", "pinned": "", "tag": ""})
        self.assertEqual((asked.limit, asked.offset, asked.pinned, asked.tag), (1, 0, None, None))
        self.assertIs(NoteFilters.model_validate({"pinned": "true"}).pinned, True)
        self.assertIs(NoteFilters.model_validate({"pinned": "yes"}).pinned, False)

    def test_a_place_in_a_checklist(self):
        self.assertIsNone(ChecklistChange.model_validate({"add": "x"}).toggle)
        self.assertEqual(ChecklistChange.model_validate({"toggle": 2}).toggle, 2)
        self.assertEqual(ChecklistChange.model_validate({"toggle": -5}).toggle, 1)


class Queries(unittest.TestCase):
    """GET /api/queries, which is answered from the generated module."""

    def test_the_queries_are_listed_with_no_file_read(self):
        # A folder with nothing in it: no queries.oql is there to read.
        with tempfile.TemporaryDirectory() as empty:
            app = create_app(Settings(port=0, owl_url="http://127.0.0.1:1", owl_token="", notes_app=Path(empty)))
            self.addCleanup(app.state.database.close)
            rows = service.queries()["rows"]
        self.assertEqual(len(rows), 40)
        self.assertEqual([row["name"] for row in rows], sorted(notesdb.QUERIES))
        self.assertEqual(rows[0], {"name": "activity_feed", "query": notesdb.QUERIES["activity_feed"]})
        self.assertFalse(hasattr(app.state.database, "queries"))
        self.assertFalse(hasattr(Settings, "queries_file"))

    def test_they_are_the_queries_of_the_file(self):
        file = Path(__file__).resolve().parents[3] / "queries.oql"
        if not file.is_file():
            self.skipTest("queries.oql is not here")
        written = load_queries(file)
        # The same names in the same order, and each one's text to the letter.
        self.assertEqual(list(notesdb.QUERIES.items()), list(written.items()))


if __name__ == "__main__":
    unittest.main()
