"""Notes: listing, reading, and every way of changing one.

A change and the activity row that records it go in one transaction, so
that neither is kept without the other.
"""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends, Query
from owl_client import NoRow, Querier, Row, Transaction

from .. import notesdb
from ..database import Db
from ..embedding import embed_note
from ..errors import invalid, missing
from ..ids import new_id
from ..inputs import ChecklistChange, GraphDepth, NewNote, NoteChanges, NoteFilters, TagChange, User, body_as

router = APIRouter()


def count_words(text: str) -> int:
    return len(text.split())


def record(tx: Transaction, who: str, what: str, note: str | None) -> None:
    notesdb.activity_insert(tx, id=new_id("a"), note=note, who=who, what=what)


def note_row(db: Querier, ident: str) -> notesdb.NoteGetRow:
    try:
        return notesdb.note_get(db, id=ident)
    except NoRow:
        raise missing("note", ident) from None


@router.get("/notes")
def list_notes(db: Db, asked: Annotated[NoteFilters, Query()]) -> dict[str, Any]:
    rows = notesdb.notes_list(
        db.client, notebook=asked.notebook, tag=asked.tag, author=asked.author, pinned=asked.pinned, offset=asked.offset, limit=asked.limit
    )
    total = notesdb.notes_count(db.client, notebook=asked.notebook, tag=asked.tag, author=asked.author, pinned=asked.pinned)["count"]
    return {"rows": rows, "total": total, "offset": asked.offset, "limit": asked.limit}


@router.post("/notes", status_code=201)
def create_note(db: Db, user: User, body: Annotated[NewNote, Depends(body_as(NewNote))]) -> dict[str, Any]:
    if not body.title:
        raise invalid("a note needs a title")
    if not body.notebook:
        raise invalid("a note needs a notebook")
    ident = new_id("n")

    def work(tx: Transaction) -> None:
        notesdb.note_insert(
            tx,
            id=ident,
            title=body.title,
            body=body.body,
            notebook=body.notebook,
            author=user,
            tags=body.tags,
            words=count_words(body.body),
            checklist=[{"text": item, "done": False} for item in body.checklist],
            embedding=embed_note(body.title, body.body, body.tags),
        )
        record(tx, user, "created", ident)

    db.client.transaction(work)
    return {"row": note_row(db.client, ident)}


@router.get("/notes/{ident}")
def get_note(db: Db, ident: str) -> dict[str, Any]:
    row = note_row(db.client, ident)
    # A note with no words to speak of has no vector, and nothing is like
    # it. Owl refuses a search for the nearest to no vector, so do not ask.
    similar: Any = []
    if row["has_vector"]:
        try:
            similar = notesdb.note_similar(db.client, id=ident, k=4)["similar"]
        except NoRow:
            pass  # The note went between the two queries.
    return {"row": row, "similar": similar}


@router.put("/notes/{ident}")
def edit_note(db: Db, user: User, ident: str, body: Annotated[NoteChanges, Depends(body_as(NoteChanges))]) -> dict[str, Any]:
    if body.title == "":
        raise invalid("a note needs a title")

    def work(tx: Transaction) -> None:
        try:
            now = notesdb.note_text(tx, id=ident)
        except NoRow:
            raise missing("note", ident) from None
        title = now["title"] if body.title is None else body.title
        text = now["body"] if body.body is None else body.body
        notesdb.note_update(
            tx,
            id=ident,
            title=title,
            body=text,
            notebook=body.notebook or None,
            words=count_words(text),
            embedding=embed_note(title, text, now["tags"]),
        )
        record(tx, user, "edited", ident)

    db.client.transaction(work)
    return {"row": note_row(db.client, ident)}


@router.delete("/notes/{ident}")
def delete_note(db: Db, user: User, ident: str) -> dict[str, Any]:
    def work(tx: Transaction) -> None:
        try:
            gone = notesdb.note_delete(tx, id=ident)
        except NoRow:
            raise missing("note", ident) from None
        # The note is gone, so the record of it names it by its title.
        record(tx, user, "deleted " + gone["title"], None)

    db.client.transaction(work)
    return {"deleted": ident}


@router.post("/notes/{ident}/pin")
def pin_note(db: Db, user: User, ident: str) -> dict[str, Any]:
    def work(tx: Transaction) -> Row:
        try:
            row = notesdb.note_pin(tx, id=ident)
        except NoRow:
            raise missing("note", ident) from None
        record(tx, user, "pinned" if row["pinned"] else "unpinned", ident)
        return row

    return {"row": db.client.transaction(work)}


@router.post("/notes/{ident}/tags")
def change_tags(db: Db, user: User, ident: str, body: Annotated[TagChange, Depends(body_as(TagChange))]) -> dict[str, Any]:
    if bool(body.add) == bool(body.remove):
        raise invalid("give a tag to add or a tag to remove")

    def work(tx: Transaction) -> Row:
        try:
            if body.add:
                row = notesdb.tag_add(tx, id=ident, tag=body.add)
            else:
                row = notesdb.tag_remove(tx, id=ident, tag=body.remove)
        except NoRow:
            raise missing("note", ident) from None
        # The tags are part of what a note is about.
        now = notesdb.note_text(tx, id=ident)
        notesdb.note_embedding(tx, id=ident, embedding=embed_note(now["title"], now["body"], now["tags"]))
        record(tx, user, "tagged " + body.add if body.add else "untagged " + body.remove, ident)
        return row

    return {"row": db.client.transaction(work)}


@router.post("/notes/{ident}/checklist")
def change_checklist(
    db: Db, user: User, ident: str, body: Annotated[ChecklistChange, Depends(body_as(ChecklistChange))]
) -> dict[str, Any]:
    if bool(body.add) == (body.toggle is not None):
        raise invalid("give an item to add or the place of one to toggle")

    def work(tx: Transaction) -> Row:
        try:
            # One of the two was given, and not both.
            if body.toggle is None:
                row = notesdb.checklist_add(tx, id=ident, text=body.add)
            else:
                row = notesdb.checklist_toggle(tx, id=ident, place=body.toggle)
        except NoRow:
            raise missing("note", ident) from None
        record(tx, user, "added an item" if body.add else "ticked an item", ident)
        return row

    return {"row": db.client.transaction(work)}


@router.get("/notes/{ident}/graph")
def note_graph(db: Db, ident: str, asked: Annotated[GraphDepth, Query()]) -> dict[str, Any]:
    note_row(db.client, ident)
    return {"rows": notesdb.note_graph(db.client, id=ident, depth=asked.depth)}
