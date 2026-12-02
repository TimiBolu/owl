"""About the service itself: its health, its queries, seeding, backup."""

from __future__ import annotations

import json
from typing import Annotated, Any

from fastapi import APIRouter, Query, Request

from .. import notesdb
from ..config import BACKEND, LANGUAGE
from ..database import Db
from ..embedding import embed, embed_note
from ..inputs import text_of

router = APIRouter()

SEEDED_COLLECTIONS = ["users", "notebooks", "notes", "links"]


@router.get("/health")
def health(db: Db) -> dict[str, Any]:
    return {"backend": BACKEND, "language": LANGUAGE, "owl": db.client.health()}


@router.get("/queries")
def queries(db: Db) -> dict[str, Any]:
    """The app's own queries, so the page can show what it asked. This is
    the one use of the text read from queries.oql: nothing is run from it."""
    return {"rows": [{"name": name, "query": db.queries[name]} for name in sorted(db.queries.names)]}


@router.get("/embed")
def embedding(text: Annotated[str, Query()] = "") -> dict[str, Any]:
    return {"vector": embed(text_of(text))}


@router.get("/catalogue")
def catalogue(db: Db) -> dict[str, Any]:
    return db.client.catalogue()


@router.post("/backup")
def backup(db: Db) -> dict[str, Any]:
    return db.client.backup()


@router.post("/seed")
def seed(db: Db, request: Request) -> dict[str, Any]:
    if notesdb.seeded(db.client)["count"] > 0:
        return {"seeded": False}
    documents = json.loads(request.app.state.settings.seed_file.read_text(encoding="utf-8"))
    for note in documents["notes"]:
        note["words"] = len(note["body"].split())
        note["embedding"] = embed_note(note["title"], note["body"], note["tags"])
    inserted = {name: len(db.client.insert(name, documents[name])) for name in SEEDED_COLLECTIONS}
    return {"seeded": True, "inserted": inserted}
