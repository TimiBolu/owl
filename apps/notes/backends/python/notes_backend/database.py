"""The Owl client, and the text of the app's queries for the page to show.

The driver does the HTTP, the error mapping, and the running again of a
transaction that lost a commit. The queries are run through the functions
in notesdb.py, on `client` or inside a transaction of it. queries.oql is
still read, once, for one route only: GET /api/queries lists every query
by name with its text.
"""

from __future__ import annotations

from typing import Annotated

from fastapi import Depends, Request
from owl_client import Client, Queries, load_queries

from .config import Settings


class Database:
    def __init__(self, settings: Settings) -> None:
        self.client = Client(settings.owl_url, settings.owl_token, transaction_attempts=3)
        self.queries: Queries = load_queries(settings.queries_file)
        """Only to be shown. Nothing is run from it."""

    def close(self) -> None:
        self.client.close()


async def _database(request: Request) -> Database:
    return request.app.state.database


Db = Annotated[Database, Depends(_database)]
