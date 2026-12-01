"""Queries kept by name in a file, so that no query text lives in code.

    -- name: orders_of
    -- Lines that start with two dashes are comments.
    orders.where { .customer == $who }

    -- name: order_count
    orders.count()

A query starts at a line `-- name: <name>` and runs to the next such line.
Other lines that start with `--` are dropped, and each query is trimmed.
"""

from __future__ import annotations

import os
from collections.abc import Iterator, Mapping

_NAME = "-- name:"


class UnknownQuery(KeyError):
    """A name that the queries file does not have."""

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.name = name

    def __str__(self) -> str:
        return f"there is no query named {self.name}"


class Queries(Mapping[str, str]):
    """Query text by name. Reads like a dict; an unknown name raises
    `UnknownQuery`. Iterating gives the names in the order of the file."""

    def __init__(self, queries: Mapping[str, str]) -> None:
        self._queries = dict(queries)

    def __getitem__(self, name: str) -> str:
        try:
            return self._queries[name]
        except KeyError:
            raise UnknownQuery(name) from None

    def __iter__(self) -> Iterator[str]:
        return iter(self._queries)

    def __len__(self) -> int:
        return len(self._queries)

    @property
    def names(self) -> list[str]:
        """The names, in the order of the file."""
        return list(self._queries)


def parse_queries(text: str) -> Queries:
    """The named queries in `text`. A name given twice is a ValueError."""
    queries: dict[str, str] = {}
    name: str | None = None
    lines: list[str] = []

    def close() -> None:
        if name is not None:
            queries[name] = "\n".join(lines).strip()

    for line in text.splitlines():
        if line.startswith(_NAME):
            close()
            name, lines = line[len(_NAME):].strip(), []
            if not name:
                raise ValueError("a `-- name:` line gives no name")
            if name in queries:
                raise ValueError(f"the query {name} is named twice")
        elif name is not None and not line.startswith("--"):
            lines.append(line)
    close()
    return Queries(queries)


def load_queries(path: str | os.PathLike[str]) -> Queries:
    """The named queries in the file at `path`, read as UTF-8."""
    with open(path, encoding="utf-8") as file:
        return parse_queries(file.read())
