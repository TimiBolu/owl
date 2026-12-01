"""Notes: listing, reading, and every way of changing one.

A change and the activity row that records it go in one transaction, so
that neither is kept without the other.
"""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends, Query
from owl_client import Row

from ..database import Database, Db, Step
from ..embedding import embed_note
from ..errors import invalid, missing
from ..ids import new_id
from ..inputs import ChecklistChange, GraphDepth, NewNote, NoteChanges, NoteFilters, TagChange, User, body_as

router = APIRouter()


def count_words(text: str) -> int:
    return len(text.split())


def record(step: Step, who: str, what: str, note: str | None) -> None:
    step.run("activity_insert", {"id": new_id("a"), "note": note, "who": who, "what": what})


def note_row(db: Database, ident: str) -> Row:
    rows = db.run("note_get", {"id": ident})
    if not rows:
        raise missing("note", ident)
    return rows[0]


@router.get("/notes")
def list_notes(db: Db, asked: Annotated[NoteFilters, Query()]) -> dict[str, Any]:
    filters = {"notebook": asked.notebook, "tag": asked.tag, "author": asked.author, "pinned": asked.pinned}
    rows = db.run("notes_list", {**filters, "offset": asked.offset, "limit": asked.limit})
    total = db.run("notes_count", filters)[0]["count"]
    return {"rows": rows, "total": total, "offset": asked.offset, "limit": asked.limit}


@router.post("/notes", status_code=201)
def create_note(db: Db, user: User, body: Annotated[NewNote, Depends(body_as(NewNote))]) -> dict[str, Any]:
    if not body.title:
        raise invalid("a note needs a title")
    if not body.notebook:
        raise invalid("a note needs a notebook")
    ident = new_id("n")

    def work(step: Step) -> None:
        step.run("note_insert", {
            "id": ident,
            "title": body.title,
            "body": body.body,
            "notebook": body.notebook,
            "author": user,
            "tags": body.tags,
            "words": count_words(body.body),
            "checklist": [{"text": item, "done": False} for item in body.checklist],
            "embedding": embed_note(body.title, body.body, body.tags),
        })
        record(step, user, "created", ident)

    db.transaction(work)
    return {"row": note_row(db, ident)}


@router.get("/notes/{ident}")
def get_note(db: Db, ident: str) -> dict[str, Any]:
    row = note_row(db, ident)
    # A note with no words to speak of has no vector, and nothing is like
    # it. Owl refuses a search for the nearest to no vector, so do not ask.
    similar = db.run("note_similar", {"id": ident, "k": 4}) if row["has_vector"] else []
    return {"row": row, "similar": similar[0]["similar"] if similar else []}


@router.put("/notes/{ident}")
def edit_note(db: Db, user: User, ident: str, body: Annotated[NoteChanges, Depends(body_as(NoteChanges))]) -> dict[str, Any]:
    if body.title == "":
        raise invalid("a note needs a title")

    def work(step: Step) -> None:
        rows = step.run("note_text", {"id": ident})
        if not rows:
            raise missing("note", ident)
        now = rows[0]
        title = now["title"] if body.title is None else body.title
        text = now["body"] if body.body is None else body.body
        step.run("note_update", {
            "id": ident,
            "title": title,
            "body": text,
            "notebook": body.notebook or None,
            "words": count_words(text),
            "embedding": embed_note(title, text, now["tags"]),
        })
        record(step, user, "edited", ident)

    db.transaction(work)
    return {"row": note_row(db, ident)}


@router.delete("/notes/{ident}")
def delete_note(db: Db, user: User, ident: str) -> dict[str, Any]:
    def work(step: Step) -> None:
        rows = step.run("note_delete", {"id": ident})
        if not rows:
            raise missing("note", ident)
        # The note is gone, so the record of it names it by its title.
        record(step, user, "deleted " + rows[0]["title"], None)

    db.transaction(work)
    return {"deleted": ident}


@router.post("/notes/{ident}/pin")
def pin_note(db: Db, user: User, ident: str) -> dict[str, Any]:
    def work(step: Step) -> Row:
        rows = step.run("note_pin", {"id": ident})
        if not rows:
            raise missing("note", ident)
        record(step, user, "pinned" if rows[0]["pinned"] else "unpinned", ident)
        return rows[0]

    return {"row": db.transaction(work)}


@router.post("/notes/{ident}/tags")
def change_tags(db: Db, user: User, ident: str, body: Annotated[TagChange, Depends(body_as(TagChange))]) -> dict[str, Any]:
    if bool(body.add) == bool(body.remove):
        raise invalid("give a tag to add or a tag to remove")

    def work(step: Step) -> Row:
        rows = step.run("tag_add" if body.add else "tag_remove", {"id": ident, "tag": body.add or body.remove})
        if not rows:
            raise missing("note", ident)
        # The tags are part of what a note is about.
        now = step.run("note_text", {"id": ident})[0]
        step.run("note_embedding", {"id": ident, "embedding": embed_note(now["title"], now["body"], now["tags"])})
        record(step, user, "tagged " + body.add if body.add else "untagged " + body.remove, ident)
        return rows[0]

    return {"row": db.transaction(work)}


@router.post("/notes/{ident}/checklist")
def change_checklist(
    db: Db, user: User, ident: str, body: Annotated[ChecklistChange, Depends(body_as(ChecklistChange))]
) -> dict[str, Any]:
    if bool(body.add) == (body.toggle is not None):
        raise invalid("give an item to add or the place of one to toggle")

    def work(step: Step) -> Row:
        if body.add:
            rows = step.run("checklist_add", {"id": ident, "text": body.add})
        else:
            rows = step.run("checklist_toggle", {"id": ident, "place": body.toggle})
        if not rows:
            raise missing("note", ident)
        record(step, user, "added an item" if body.add else "ticked an item", ident)
        return rows[0]

    return {"row": db.transaction(work)}


@router.get("/notes/{ident}/graph")
def note_graph(db: Db, ident: str, asked: Annotated[GraphDepth, Query()]) -> dict[str, Any]:
    note_row(db, ident)
    return {"rows": db.run("note_graph", {"id": ident, "depth": asked.depth})}
