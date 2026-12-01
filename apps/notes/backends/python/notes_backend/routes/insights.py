"""What the notes add up to: tags, the insights, and what has happened."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Query

from ..database import Db
from ..inputs import FeedLength

router = APIRouter()

# Each is the query `stats_<name>`, and a list of that name in the answer.
STATS = ["notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"]


@router.get("/tags")
def tags(db: Db) -> dict[str, Any]:
    return {"rows": db.run("tags")}


@router.get("/stats")
def stats(db: Db) -> dict[str, Any]:
    return {name: db.run("stats_" + name) for name in STATS}


@router.get("/activity")
def activity(db: Db, asked: Annotated[FeedLength, Query()]) -> dict[str, Any]:
    return {"rows": db.run("activity_feed", {"limit": asked.limit})}
