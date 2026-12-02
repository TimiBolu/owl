"""The Owl client.

The driver does the HTTP, the error mapping, and the running again of a
transaction that lost a commit. The queries are run through the functions
in notesdb.py, on `client` or inside a transaction of it. Their text, for
GET /api/queries to list, is in that module too: queries.oql is not read
when the backend runs.
"""

from __future__ import annotations

from typing import Annotated

from fastapi import Depends, Request
from owl_client import Client

from .config import Settings


class Database:
    def __init__(self, settings: Settings) -> None:
        self.client = Client(settings.owl_url, settings.owl_token, transaction_attempts=3)

    def close(self) -> None:
        self.client.close()


async def _database(request: Request) -> Database:
    return request.app.state.database


Db = Annotated[Database, Depends(_database)]
