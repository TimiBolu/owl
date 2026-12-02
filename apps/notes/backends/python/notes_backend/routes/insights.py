"""What the notes add up to: tags, the insights, and what has happened."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Query

from .. import notesdb
from ..database import Db
from ..inputs import FeedLength

router = APIRouter()

# Each is a list in the answer, under its name here, in this order.
STATS = {
    "notebooks": notesdb.stats_notebooks,
    "months": notesdb.stats_months,
    "authors": notesdb.stats_authors,
    "longest": notesdb.stats_longest,
    "shared_tags": notesdb.stats_shared_tags,
    "themes": notesdb.stats_themes,
    "todos": notesdb.stats_todos,
    "progress": notesdb.stats_progress,
    "attention": notesdb.stats_attention,
    "sizes": notesdb.stats_sizes,
    "owners": notesdb.stats_owners,
}


@router.get("/tags")
def tags(db: Db) -> dict[str, Any]:
    return {"rows": notesdb.tags(db.client)}


@router.get("/stats")
def stats(db: Db) -> dict[str, Any]:
    return {name: query(db.client) for name, query in STATS.items()}


@router.get("/activity")
def activity(db: Db, asked: Annotated[FeedLength, Query()]) -> dict[str, Any]:
    return {"rows": notesdb.activity_feed(db.client, limit=asked.limit)}
