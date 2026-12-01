"""The Owl client and the app's named queries, wired together.

The driver does the HTTP, the error mapping, and the running again of a
transaction that lost a commit. The queries come from queries.oql, read by
the driver. What is added here is only running a query by its name.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Annotated, Any, Protocol, TypeVar

from fastapi import Depends, Request
from owl_client import Client, Params, Queries, Row, load_queries

from .config import Settings

T = TypeVar("T")


class _RunsQueries(Protocol):
    def query(self, text: str, params: Params | None = None) -> list[Row]: ...


class Step:
    """Runs named queries, on the client or inside one transaction."""

    def __init__(self, target: _RunsQueries, queries: Queries) -> None:
        self._target = target
        self.queries = queries

    def run(self, name: str, params: dict[str, Any] | None = None) -> list[Row]:
        return self._target.query(self.queries[name], params)


class Database(Step):
    def __init__(self, settings: Settings) -> None:
        self.client = Client(settings.owl_url, settings.owl_token, transaction_attempts=3)
        super().__init__(self.client, load_queries(settings.queries_file))

    def transaction(self, work: Callable[[Step], T]) -> T:
        """Do `work` in one transaction and give what it returned. The
        driver runs `work` again if another writer's commit got in first."""
        return self.client.transaction(lambda tx: work(Step(tx, self.queries)))

    def close(self) -> None:
        self.client.close()


async def _database(request: Request) -> Database:
    return request.app.state.database


Db = Annotated[Database, Depends(_database)]
