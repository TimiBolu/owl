import ast
import contextlib
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from owl_client import Client, NoRow, OwlError, OwlUnreachable, QueriesChanged, load_queries, many, one, signature
from owl_client.gen import Query, Refused, class_name, clashes, function_name, generate, main, parameter_name, python_type, read, render

from .server import REPOSITORY, TOKEN, LossyProxy, start
from .test_client import SHOP, Shop

DRIVER = Path(__file__).resolve().parents[1]

QUERIES = """-- The shop's queries.

-- name: open_orders
-- Orders of one customer, largest first.
-- A note left out means any.
orders.where { .customer == $who && ($note == null || .note == $note) }
  .sort { .total desc }
  .select { id, total, stock, note, placed, items, who: .customer.name }

-- name: order_count
orders.count()

-- name: order_get
orders.where { .id == $id }.select { id, total }

-- name: restock
orders.where { .id == $id }.update { stock: .stock + $by }.select { id, stock }

-- name: by_customer
orders.group_by { .customer }
"""


class Types(unittest.TestCase):
    def test_types_as_python_writes_them(self):
        for declared, want in {
            "String": "str",
            "Integer": "int",
            "Float": "float",
            "Boolean": "bool",
            "DateTime": "str",
            "Ref(users)": "str",
            "Vector(64)": "list[float]",
            "Optional(Ref(notebooks))": "str | None",
            "Optional(Integer)": "int | None",
            "List(String)": "list[str]",
            "List(Optional(String))": "list[str | None]",
            "Optional(List(String))": "list[str] | None",
            "Optional(Vector(64))": "list[float] | None",
            "{ text: String, done: Boolean }": "dict[str, Any]",
            "List({ text: String, done: Boolean })": "list[dict[str, Any]]",
            "Any": "Any",
            "Optional(Any)": "Any",
            "Object": "Any",
            " String ": "str",
        }.items():
            self.assertEqual(python_type(declared), want, declared)

    def test_objects_inside_lists_objects_and_optionals(self):
        for declared, want in {
            # A select inside a select.
            "List({ id: String, name: String })": "list[dict[str, Any]]",
            "List({ what: String, at: DateTime, who: String })": "list[dict[str, Any]]",
            # An object that may not be there.
            "Optional({ id: String, name: String })": "dict[str, Any] | None",
            "Optional(List({ id: String, name: String }))": "list[dict[str, Any]] | None",
            "List(Optional({ id: String }))": "list[dict[str, Any] | None]",
            # Objects inside objects, and lists inside those.
            "{ id: String, owner: { id: String, name: String } }": "dict[str, Any]",
            "{ id: String, tags: List(String), owner: Optional({ name: String }) }": "dict[str, Any]",
            "List({ id: String, tags: List(String), lines: List({ sku: String, parts: List(Integer) }) })": "list[dict[str, Any]]",
            "Optional({ id: String, lines: List({ sku: String, at: Optional(DateTime) }) })": "dict[str, Any] | None",
            "List(List({ id: String }))": "list[list[dict[str, Any]]]",
            "Optional(Optional({ id: String }))": "dict[str, Any] | None",
            "List(Ref(users))": "list[str]",
            "List(Vector(3))": "list[list[float]]",
            # Brackets inside an object do not make it a list or an optional.
            "{ tags: List(String) }": "dict[str, Any]",
            "{ note: Optional(String) }": "dict[str, Any]",
        }.items():
            self.assertEqual(python_type(declared), want, declared)

    def test_rows_that_hold_objects_are_written_and_are_python(self):
        code = render("queries.oql", [Query("notebook_get", [], "x", {
            "one": True, "takes": [{"name": "lines", "type": "List({ sku: String, parts: List(Integer) })"}, {"name": "owner", "type": "Optional({ id: String })"}],
            "gives": [
                {"name": "id", "type": "String"},
                {"name": "children", "type": "List({ id: String, name: String, tags: List(String) })"},
                {"name": "owner", "type": "{ id: String, name: String, last: Optional({ at: DateTime }) }"},
                {"name": "parent", "type": "Optional({ id: String, name: String })"},
            ],
        })])
        self.assertIn("from typing import Any, TypedDict\n", code)
        self.assertIn("class _NotebookGetRowRequired(TypedDict):", code)
        self.assertIn("    children: list[dict[str, Any]]\n    owner: dict[str, Any]\n", code)
        # An optional object is a key that may be absent, like any optional field.
        self.assertIn("class NotebookGetRow(_NotebookGetRowRequired, total=False):", code)
        self.assertIn("    parent: dict[str, Any] | None\n", code)
        self.assertIn("def notebook_get(db: Querier, *, lines: list[dict[str, Any]], owner: dict[str, Any] | None = None) -> NotebookGetRow:", code)
        module: dict = {}
        exec(compile(code, "queries.py", "exec"), module)
        self.assertEqual(module["NotebookGetRow"].__optional_keys__, {"parent"})
        ast.parse(code, feature_version=(3, 10))

    def test_names_as_python_writes_them(self):
        for name, want in {"notes_list": "notes_list", "note-get": "note_get", "class": "class_", "None": "None_", "match": "match", "verify": "verify", "2nd": "x2nd"}.items():
            self.assertEqual(function_name(name), want)
        for name, want in {"notes_list": "NotesList", "id": "Id", "note-get": "NoteGet", "k": "K", "2nd": "X2nd"}.items():
            self.assertEqual(class_name(name), want)
        for name, want in {"id": "id", "from": "from_", "db": "db_", "least": "least"}.items():
            self.assertEqual(parameter_name(name), want)

    def test_a_file_is_read_with_each_querys_comment(self):
        found = read("-- A file.\n\n-- name: one\n-- What it is for,\n-- on two lines.\nnotes.select { id }\n-- Not its comment.\n\n-- name: two\nnotes.count()\n")
        self.assertEqual([query.name for query in found], ["one", "two"])
        self.assertEqual(found[0].doc, ["What it is for,", "on two lines."])
        self.assertEqual(found[0].text, "notes.select { id }")
        self.assertEqual((found[1].doc, found[1].text), ([], "notes.count()"))

    def test_a_signature_is_one_line(self):
        self.assertEqual(signature({
            "ok": True, "one": True, "writes": True,
            "takes": [{"name": "a", "type": "String"}, {"name": "b", "type": "Optional(Integer)"}],
            "gives": [{"name": "x", "type": "Ref(users)"}],
        }), "takes(a:String, b:Optional(Integer)) gives(x:Ref(users)) one writes")
        self.assertEqual(signature({"ok": True, "one": False, "writes": False, "takes": [], "gives": None}), "takes() gives rows")
        self.assertEqual(signature({"ok": True, "takes": [], "gives": []}), "takes() gives()")

    def test_the_code_written_is_python(self):
        code = render("queries.oql", [
            Query("note_get", ["One note.", "", 'With a "quoted" word.'], "notes.where { .id == $id }.select { id, title }", {
                "one": True, "writes": False,
                "takes": [{"name": "id", "type": "String"}],
                "gives": [{"name": "id", "type": "String"}, {"name": "updated", "type": "DateTime"}, {"name": "parent", "type": "Optional(String)"}],
            }),
            Query("tags", [], "notes.group_by { .tags }", {"one": False, "writes": False, "takes": [], "gives": None}),
            Query("note_pin", [], 'notes.where { .id == $id && .title ~ "\\d" }.update { pinned: $class }', {
                "one": False, "writes": True,
                "takes": [{"name": "class", "type": "Optional(Boolean)"}, {"name": "id", "type": "String"}],
                "gives": [{"name": "id", "type": "String"}, {"name": "from", "type": "Any"}],
            }),
        ])
        for want in [
            "# Generated by owl_client.gen from queries.oql. Do not edit: run it again.",
            "from typing import Any, TypedDict\n",
            "from owl_client import Client, Querier, Row, many, one, verify_queries\n",
            # An optional field is a key of its own class, which may be absent.
            "class _NoteGetRowRequired(TypedDict):",
            "    updated: str\n",
            "class NoteGetRow(_NoteGetRowRequired, total=False):",
            "    parent: str | None\n",
            "def note_get(db: Querier, *, id: str) -> NoteGetRow:",
            '    """One note.\n\n    With a "quoted" word.\n\n    Runs the query note_get, which reads and gives one row, or raises NoRow.\n    """\n',
            '    return one(db, _NOTE_GET, {"id": id}, reads=True)',
            "def tags(db: Querier) -> list[Row]:",
            "    return many(db, _TAGS, reads=True)",
            # A field Python would not take as a name, and a parameter of the same kind.
            'NotePinRow = TypedDict("NotePinRow", {\n    "id": str,\n    "from": Any,\n})',
            "def note_pin(db: Querier, *, id: str, class_: bool | None = None) -> list[NotePinRow]:",
            # A statement that writes is not marked as a read.
            '    return many(db, _NOTE_PIN, {"class": class_, "id": id})',
            # The queries themselves, by name, in the order of the file.
            'QUERIES: dict[str, str] = {\n    "note_get": _NOTE_GET,\n    "tags": _TAGS,\n    "note_pin": _NOTE_PIN,\n}\n"""The text of every query',
            '    ("note_get", "takes(id:String) gives(id:String, updated:DateTime, parent:Optional(String)) one"),',
            "def verify(db: Client) -> None:",
        ]:
            self.assertIn(want, code)
        module: dict = {}
        exec(compile(code, "queries.py", "exec"), module)
        self.assertEqual(module["_NOTE_PIN"], 'notes.where { .id == $id && .title ~ "\\d" }.update { pinned: $class }')
        self.assertEqual(list(module["QUERIES"].items()), [
            ("note_get", "notes.where { .id == $id }.select { id, title }"),
            ("tags", "notes.group_by { .tags }"),
            ("note_pin", 'notes.where { .id == $id && .title ~ "\\d" }.update { pinned: $class }'),
        ])
        # `verify` asks about the texts of that table, in its order.
        asked = []

        class Asked:
            def check(self, text):
                asked.append(text)
                return {"ok": True, "takes": [], "gives": None}

        with self.assertRaises(QueriesChanged):
            module["verify"](Asked())
        self.assertEqual(asked, list(module["QUERIES"].values()))
        self.assertEqual(module["NoteGetRow"].__required_keys__, {"id", "updated"})
        self.assertEqual(module["NoteGetRow"].__optional_keys__, {"parent"})
        self.assertEqual(list(module["NoteGetRow"].__annotations__), ["id", "updated", "parent"])
        # Nothing in it is newer than Python 3.10.
        ast.parse(code, feature_version=(3, 10))
        self.assertNotIn("NotRequired", code)

    def test_rows_whose_optional_fields_python_would_not_name(self):
        def row(*gives):
            return render("queries.oql", [Query("q", [], "x", {"takes": [], "gives": [{"name": name, "type": of} for name, of in gives]})])

        code = row(("id", "String"), ("from", "Optional(String)"))
        self.assertIn('_QRowOptional = TypedDict("_QRowOptional", {\n    "from": str | None,\n}, total=False)', code)
        self.assertIn("class QRow(_QRowRequired, _QRowOptional):", code)
        module: dict = {}
        exec(compile(code, "queries.py", "exec"), module)
        self.assertEqual((module["QRow"].__required_keys__, module["QRow"].__optional_keys__), ({"id"}, {"from"}))

        # With nothing but optional fields, or none, a row is one class.
        self.assertIn("class QRow(TypedDict, total=False):\n", row(("note", "Optional(String)")))
        self.assertIn("class QRow(TypedDict):\n", row(("id", "String")))
        self.assertNotIn("_QRowRequired", row(("id", "String")))

    def test_two_queries_cannot_be_one_name(self):
        def told(*names):
            return clashes([Query(name) for name in names])

        self.assertEqual(told("users", "user_get", "note-get", "class", "Users2"), [])
        # The same function.
        self.assertEqual(told("a-b", "x", "a_b"), [
            "the queries a-b and a_b would both be written as the function a_b: give one of them another name"])
        # The same row class, though the functions differ.
        self.assertEqual(told("note_get", "noteGet"), [
            "the queries note_get and noteGet would both be written as the row class NoteGetRow: give one of them another name"])
        # The same constant for the text.
        self.assertEqual(told("tags", "Tags"), [
            "the queries tags and Tags would both be written as the constant that holds the text _TAGS: give one of them another name"])
        # One query's function is another's row class.
        self.assertEqual(told("note", "NoteRow"), [
            "the queries note and NoteRow would both be written as NoteRow, the row class of note and the function of NoteRow: give one of them another name"])
        # A word Python keeps gets an underscore, and that name can be taken too.
        self.assertEqual(told("class", "class_"), [
            "the queries class and class_ would both be written as the function class_: give one of them another name"])
        # Every clash is told, each pair once.
        self.assertEqual(len(told("a-b", "a_b", "a.b", "tags", "Tags")), 3)

    def test_a_query_cannot_take_a_name_the_module_keeps(self):
        for name, why in {
            "verify": "the query verify would be written as the function verify, which is the function that checks the queries in every written module: give the query another name",
            "QUERIES": "the query QUERIES would be written as the function QUERIES, which is the text of every query in every written module: give the query another name",
            "_signatures": "the function _signatures, which is what `verify` compares",
            "one": "the function one, which is imported from owl_client",
            "many": "the function many, which is imported from owl_client",
            "Row": "the function Row, which is imported from owl_client",
            "Any": "the function Any, which is imported from typing",
        }.items():
            found = clashes([Query("users"), Query(name)])
            self.assertEqual(len(found), 1, name)
            self.assertIn(why, found[0])
        # Names near those are free.
        self.assertEqual(clashes([Query("queries"), Query("signatures"), Query("verify_"), Query("rows")]), [])
        # Every name the written module has apart from its queries' is kept.
        code = render("queries.oql", [
            Query("a", checked={"takes": [], "gives": None}),
            Query("b", checked={"one": True, "takes": [{"name": "x", "type": "Any"}], "gives": [{"name": "id", "type": "String"}]}),
        ])
        declared: set[str] = set()
        for node in ast.parse(code).body:
            if isinstance(node, ast.ImportFrom):
                declared.update(alias.asname or alias.name for alias in node.names)
            elif isinstance(node, (ast.FunctionDef, ast.ClassDef)):
                declared.add(node.name)
            elif isinstance(node, (ast.Assign, ast.AnnAssign)):
                declared.update(target.id for target in (node.targets if isinstance(node, ast.Assign) else [node.target]))
        for kept in declared - {"a", "_A", "b", "_B", "BRow"}:
            self.assertEqual(len(clashes([Query(kept)])), 1, kept)
        self.assertGreaterEqual(declared, {"verify", "QUERIES", "one", "many", "Any", "TypedDict"})

    def test_a_clash_is_refused_before_the_server_is_asked(self):
        def never(text):
            self.fail("the server was asked")

        with self.assertRaises(Refused) as raised:
            generate("-- name: a-b\nx\n-- name: a_b\ny\n-- name: verify\nz\n", "queries.oql", never)
        self.assertEqual(str(raised.exception), (
            "queries.oql: the queries a-b and a_b would both be written as the function a_b: give one of them another name\n"
            "  the query verify would be written as the function verify, which is the function that checks the queries in every written module: give the query another name"))
        with self.assertRaises(Refused):
            render("queries.oql", [Query("a-b", checked={"takes": [], "gives": None}), Query("a_b", checked={"takes": [], "gives": None})])

    def test_a_file_with_no_query_or_a_name_twice_is_refused(self):
        with self.assertRaises(Refused):
            generate("-- nothing here\n", "queries.oql", lambda text: {"ok": True})
        with self.assertRaises(Refused) as raised:
            generate("-- name: a\nx\n-- name: a\ny\n", "queries.oql", lambda text: {"ok": True})
        self.assertEqual(str(raised.exception), "queries.oql: the query a is named twice")


def load(path: Path):
    """The module in the file at `path`."""
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Generated(Shop):
    """The generator run on a queries file, and what it wrote put to use."""

    def setUp(self) -> None:
        super().setUp()
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.queries = self.folder / "queries.oql"
        self.queries.write_text(QUERIES, encoding="utf-8")
        self.out = self.folder / "shopdb.py"

    def generate(self):
        self.assertEqual(main(["--queries", str(self.queries), "--out", str(self.out), "--url", self.url, "--token", TOKEN]), 0)
        return load(self.out)

    def test_the_functions_take_and_give_what_the_queries_do(self):
        shopdb = self.generate()
        shopdb.verify(self.db)

        orders = shopdb.open_orders(self.db, who="c2")
        self.assertEqual(len(orders), 1)
        order = orders[0]
        self.assertEqual((order["id"], order["total"], order["stock"], order["note"], order["who"]), ("o2", 40.0, 10, "gift", "Bo"))
        self.assertTrue(order["placed"].startswith("2026-02-01T00:00:00"))
        self.assertEqual(shopdb.open_orders(self.db, who="c1")[0]["items"], [{"sku": "a", "qty": 2}])
        # An optional parameter left out is null; given, it is the value.
        self.assertEqual(shopdb.open_orders(self.db, who="c2", note="other"), [])
        self.assertEqual(shopdb.open_orders.__doc__.splitlines()[0], "Orders of one customer, largest first.")
        # Parameters are given by name.
        with self.assertRaises(TypeError):
            shopdb.open_orders(self.db, "c2")
        with self.assertRaises(TypeError):
            shopdb.open_orders(self.db)

        # One row, or the error that says there is none.
        self.assertEqual(shopdb.order_count(self.db), {"count": 2})
        self.assertEqual(shopdb.order_get(self.db, id="o1"), {"id": "o1", "total": 12.5})
        with self.assertRaises(NoRow) as raised:
            shopdb.order_get(self.db, id="nowhere")
        self.assertIsInstance(raised.exception, LookupError)

        # Rows that cannot be told are the dicts the server sent.
        self.assertEqual(len(shopdb.by_customer(self.db)), 2)

        # The same function inside a transaction.
        self.assertEqual(self.db.transaction(lambda tx: shopdb.restock(tx, id="o1", by=5)), {"id": "o1", "stock": 15})
        self.assertEqual(shopdb.restock(self.db, id="o1", by=1)["stock"], 16)

    def test_a_read_carries_no_key_and_a_write_does(self):
        shopdb = self.generate()
        proxy = LossyProxy(self.url)
        self.addCleanup(proxy.close)
        lossy = Client(proxy.url, TOKEN)
        self.addCleanup(lossy.close)

        # A read whose answer is lost is not sent again.
        proxy.lose("/v1/query")
        with self.assertRaises(OwlUnreachable):
            shopdb.order_count(lossy)
        self.assertEqual(shopdb.order_count(lossy), {"count": 2})
        shopdb.open_orders(lossy, who="c1")
        self.assertEqual([key for _, path, key in proxy.requests if path.endswith("/v1/query")], [None, None, None])

        # A write is, with the key it had, and is carried out once.
        proxy.lose("/v1/query")
        self.assertEqual(shopdb.restock(lossy, id="o1", by=1), {"id": "o1", "stock": 11})
        first, second = [key for _, path, key in proxy.requests if path.endswith("/v1/query")][3:]
        self.assertTrue(first)
        self.assertEqual(first, second)

    def test_many_and_one_run_a_statement_held_by_hand(self):
        self.assertEqual(many(self.db, "customers.sort { .id }.select { id }", reads=True), [{"id": "c1"}, {"id": "c2"}])
        self.assertEqual(one(self.db, "customers.where { .id == $id }.select { name }", {"id": "c1"}), {"name": "Ada"})
        with self.assertRaises(NoRow):
            one(self.db, "customers.where { .id == $id }", {"id": "nobody"})
        self.assertEqual(self.db.query("orders.count()", reads=True), [{"count": 2}])

    def test_a_misspelt_field_stops_the_generator(self):
        self.queries.write_text(QUERIES + "\n-- name: dear_orders\norders.where { .totl > $least }\n", encoding="utf-8")
        # Run as a person would, with the server named in the environment.
        ran = subprocess.run(
            [sys.executable, "-m", "owl_client.gen", "--queries", str(self.queries), "--out", str(self.out)],
            cwd=DRIVER, env={**os.environ, "OWL_URL": self.url, "OWL_TOKEN": TOKEN}, capture_output=True, text=True)
        self.assertEqual(ran.returncode, 1)
        self.assertIn("the schema does not accept 1 of the queries in queries.oql:", ran.stderr)
        self.assertIn("  dear_orders: ", ran.stderr)
        self.assertIn("'totl'", ran.stderr)
        self.assertFalse(self.out.exists())

        # Put right, the same command writes the file.
        self.queries.write_text(QUERIES, encoding="utf-8")
        ran = subprocess.run(
            [sys.executable, "-m", "owl_client.gen", "--queries", str(self.queries), "--out", str(self.out)],
            cwd=DRIVER, env={**os.environ, "OWL_URL": self.url, "OWL_TOKEN": TOKEN}, capture_output=True, text=True)
        self.assertEqual((ran.returncode, ran.stderr), (0, ""))
        self.assertTrue(self.out.read_text(encoding="utf-8").startswith("# Generated by owl_client.gen from queries.oql."))

    def test_a_clash_of_names_stops_the_generator(self):
        for added, said in {
            # A name given twice.
            "-- name: order_get\norders.count()\n": "owl_client.gen: queries.oql: the query order_get is named twice\n",
            # Two names that are one function in Python.
            "-- name: order-get\norders.count()\n": (
                "owl_client.gen: queries.oql: the queries order_get and order-get would both be written as "
                "the function order_get: give one of them another name\n"),
            # Two names that are one row class.
            "-- name: orderGet\norders.count()\n": (
                "owl_client.gen: queries.oql: the queries order_get and orderGet would both be written as "
                "the row class OrderGetRow: give one of them another name\n"),
            # A name the module has for itself.
            "-- name: verify\norders.count()\n": (
                "owl_client.gen: queries.oql: the query verify would be written as the function verify, which is "
                "the function that checks the queries in every written module: give the query another name\n"),
            "-- name: QUERIES\norders.count()\n": (
                "owl_client.gen: queries.oql: the query QUERIES would be written as the function QUERIES, which is "
                "the text of every query in every written module: give the query another name\n"),
        }.items():
            with self.subTest(added=added):
                self.queries.write_text(QUERIES + "\n" + added, encoding="utf-8")
                ran = subprocess.run(
                    [sys.executable, "-m", "owl_client.gen", "--queries", str(self.queries), "--out", str(self.out)],
                    cwd=DRIVER, env={**os.environ, "OWL_URL": self.url, "OWL_TOKEN": TOKEN}, capture_output=True, text=True)
                self.assertEqual((ran.returncode, ran.stdout, ran.stderr), (1, "", said))
                self.assertFalse(self.out.exists())

        # A word Python keeps is no clash: it gets an underscore.
        self.queries.write_text(QUERIES + "\n-- name: class\norders.count()\n", encoding="utf-8")
        shopdb = self.generate()
        self.assertEqual(shopdb.class_(self.db), {"count": 2})
        self.assertEqual(shopdb.QUERIES["class"], "orders.count()")

    def test_the_queries_are_given_by_name_in_the_order_of_the_file(self):
        shopdb = self.generate()
        self.assertEqual(list(shopdb.QUERIES), ["open_orders", "order_count", "order_get", "restock", "by_customer"])
        self.assertEqual(shopdb.QUERIES["order_count"], "orders.count()")
        # The text is what `load_queries` reads from the file, so the file need not be read.
        self.assertEqual(shopdb.QUERIES, dict(load_queries(self.queries)))
        self.assertEqual(self.db.query(shopdb.QUERIES["order_get"], {"id": "o1"}), [{"id": "o1", "total": 12.5}])
        self.assertIn("in the order of that\nfile", self.out.read_text(encoding="utf-8"))

    def test_no_server_is_said_plainly(self):
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            self.assertEqual(main(["--queries", str(self.queries), "--out", str(self.out), "--url", ""]), 1)
            self.assertEqual(main(["--queries", str(self.queries), "--out", str(self.out), "--url", "http://127.0.0.1:1"]), 1)
        self.assertIn("owl_client.gen: no server: give --url or set OWL_URL", said.getvalue())
        self.assertIn("owl_client.gen: ask the server about open_orders: ", said.getvalue())
        self.assertFalse(self.out.exists())

    def test_verify_says_when_the_schema_has_moved_on(self):
        shopdb = self.generate()
        shopdb.verify(self.db)

        moved = SHOP.replace("total: Float", "amount: Float").replace("stock: Integer = 0", "stock: Float = 0.0")
        self.assertNotEqual(moved, SHOP)
        with self.assertRaises(QueriesChanged) as raised:
            shopdb.verify(start(self, moved))
        message = str(raised.exception)
        self.assertIn("run `python -m owl_client.gen` again", message)
        # Queries the schema no longer accepts, with the server's words.
        self.assertIn("  open_orders: the server does not accept it: ", message)
        self.assertIn("  order_get: the server does not accept it: ", message)
        self.assertIn("'total'", message)
        # One it accepts, that now gives something else.
        self.assertIn("  restock: was takes(by:Any, id:String) gives(id:String, stock:Integer) one writes; is takes(by:Any, id:String) gives(id:String, stock:Float) one writes", message)
        # The ones that still fit are not named.
        self.assertNotIn("order_count", message)
        self.assertNotIn("by_customer", message)


class Kinds(Shop):
    def test_what_owl_refuses_is_told_by_kind(self):
        with self.assertRaises(OwlError) as raised:
            self.db.query('customers.insert { id: "c3", name: "Cy", email: "ada@x.org" }')
        error = raised.exception
        self.assertEqual(error.problem_code, "not_unique")
        self.assertEqual(
            (error.is_not_unique, error.is_missing_reference, error.is_still_referenced, error.is_check_failed),
            (True, False, False, False))

        with self.assertRaises(OwlError) as raised:
            self.db.query('orders.insert { id: "o9", customer: "nobody", total: 1.0, placed: "2026-01-01", items: [] }')
        self.assertTrue(raised.exception.is_missing_reference)

        with self.assertRaises(OwlError) as raised:
            self.db.query('customers.where { .id == "c1" }.delete()')
        self.assertTrue(raised.exception.is_still_referenced)
        self.assertEqual(self.count(), 2)

    def test_a_schemas_check_that_does_not_hold(self):
        self.db.script("schema stock { id: String, left: Integer, check(.left >= 0) }")
        with self.assertRaises(OwlError) as raised:
            self.db.query('stock.insert { id: "s1", left: -1 }')
        self.assertTrue(raised.exception.is_check_failed)
        # The same refusal of `insert` is told the same way.
        with self.assertRaises(OwlError) as raised:
            self.db.insert("stock", [{"id": "s1", "left": -1}])
        self.assertEqual((raised.exception.code, raised.exception.problem_code), ("rejected", "check_failed"))
        self.assertTrue(raised.exception.is_check_failed)

    def test_a_failure_that_is_no_refusal_has_no_kind(self):
        for error in [OwlError(500, "internal", "it broke"), OwlError(400, "rejected", "no", "not a dict"), OwlUnreachable("http://x", "gone")]:
            self.assertEqual(error.problem_code, "")
            self.assertFalse(error.is_not_unique or error.is_missing_reference or error.is_still_referenced or error.is_check_failed)


class NotesApp(unittest.TestCase):
    def test_the_notes_backends_module_is_what_the_generator_writes_now(self):
        """So that it cannot fall behind schema.oql or queries.oql unseen."""
        notes = REPOSITORY / "apps" / "notes"
        committed = notes / "backends" / "python" / "notes_backend" / "notesdb.py"
        if not committed.is_file():
            self.skipTest("the notes app is not here")
        db = start(self, (notes / "schema.oql").read_text(encoding="utf-8"))
        written = generate((notes / "queries.oql").read_text(encoding="utf-8"), "queries.oql", db.check)
        self.assertEqual(
            committed.read_text(encoding="utf-8"), written,
            "apps/notes/backends/python/notes_backend/notesdb.py is behind: generate it again (see that backend's README)")
        load(committed).verify(db)


if __name__ == "__main__":
    unittest.main()
