"""What the functions written by `owl_client.gen` are made of.

A generated function is a named query's text, its parameters by name, and
one call to `many` or `one`. `verify_queries` is the check a program makes
when it starts: that the server still takes and gives what the functions
were written for.
"""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from typing import Any, Union

from .client import Client, Params, Transaction

Querier = Union[Client, Transaction]
"""What runs a statement: a client, or a transaction to run it inside one."""


class NoRow(LookupError):
    """A statement that gives one row gave none."""

    def __init__(self) -> None:
        super().__init__("owl: the statement gave no row")


class QueriesChanged(Exception):
    """The server no longer accepts some generated queries, or now takes or
    gives something else for them. The message names each one."""


def many(db: Querier, text: str, params: Params | None = None, *, reads: bool = False) -> list[Any]:
    """Run a statement and return its rows, as the dicts the server sent.
    They are typed as whatever the caller says they are: nothing is
    converted or looked at. `reads` is that of `Client.query`."""
    return db.query(text, params, reads=reads)


def one(db: Querier, text: str, params: Params | None = None, *, reads: bool = False) -> Any:
    """Run a statement that gives one row at most and return the row.
    With no row it raises `NoRow`."""
    rows = db.query(text, params, reads=reads)
    if not rows:
        raise NoRow()
    return rows[0]


def signature(checked: Mapping[str, Any]) -> str:
    """What a checked statement takes and gives, on one line:

        takes(least:Float, who:Ref(customers)) gives(id:String, total:Float) one writes

    `checked` is an answer of `Client.check` for a statement it accepted.
    Two statements with the same signature are used the same way by code.
    The drivers for the other languages write the same line."""

    def fields(listed: Iterable[Mapping[str, str]]) -> str:
        return ", ".join(f"{field['name']}:{field['type']}" for field in listed)

    gives = checked.get("gives")
    line = f"takes({fields(checked.get('takes') or [])})"
    line += " gives rows" if gives is None else f" gives({fields(gives)})"
    if checked.get("one"):
        line += " one"
    if checked.get("writes"):
        line += " writes"
    return line


def verify_queries(db: Client, made: Iterable[tuple[str, str, str]]) -> None:
    """Ask the server about every query again and compare the answer with
    what the code was written for. `made` is each query's name, text and
    signature, as `owl_client.gen` wrote them.

    Raises `QueriesChanged`, naming each query the server no longer
    accepts or whose signature is now another: the schema has moved on and
    the code is to be generated again. A server that cannot be asked raises
    its `OwlError`."""
    changed = []
    for name, text, was in made:
        checked = db.check(text)
        if not checked.get("ok"):
            changed.append(f"{name}: the server does not accept it: {reason(checked)}")
        elif signature(checked) != was:
            changed.append(f"{name}: was {was}; is {signature(checked)}")
    if changed:
        raise QueriesChanged(
            "the queries no longer fit the schema; run `python -m owl_client.gen` again:\n  " + "\n  ".join(changed))


def reason(checked: Mapping[str, Any]) -> str:
    """Why the server did not accept a checked statement, in its own words."""
    problem = checked.get("problem")
    if isinstance(problem, dict) and isinstance(problem.get("message"), str):
        return problem["message"]
    return str(problem)
