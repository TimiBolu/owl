"""The console: queries a person types.

These are the only routes that send Owl text that is not from queries.oql.
What is typed is only ever read, and only for so long: Owl is asked to
refuse a write and to stop at a budget of time and rows.
"""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends

from ..database import Database, Db
from ..errors import invalid
from ..inputs import ConsoleQuery, body_as

router = APIRouter(prefix="/console")

MAX_MS = 2000
MAX_ROWS = 5000


async def typed_query(body: Annotated[ConsoleQuery, Depends(body_as(ConsoleQuery))]) -> str:
    if not body.query:
        raise invalid("write a query")
    return body.query


Typed = Annotated[str, Depends(typed_query)]


def run_read_only(db: Database, query: str) -> dict[str, Any]:
    return {"rows": db.client.query(query, read_only=True, max_ms=MAX_MS, max_rows=MAX_ROWS)}


@router.post("/check")
def check(db: Db, query: Typed) -> dict[str, Any]:
    return db.client.check(query)


@router.post("/run")
def run(db: Db, query: Typed) -> dict[str, Any]:
    return run_read_only(db, query)


@router.post("/explain")
def explain(db: Db, query: Typed) -> dict[str, Any]:
    return run_read_only(db, query.rstrip().rstrip(";") + "\n.explain()")
