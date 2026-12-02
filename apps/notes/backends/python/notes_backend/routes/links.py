"""Links from one note to another."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends
from owl_client import NoRow, Transaction

from .. import notesdb
from ..database import Db
from ..errors import invalid, missing
from ..ids import new_id
from ..inputs import NewLink, User, body_as
from .notes import record

router = APIRouter()


@router.post("/links", status_code=201)
def create_link(db: Db, user: User, body: Annotated[NewLink, Depends(body_as(NewLink))]) -> dict[str, Any]:
    if not body.source or not body.target or body.source == body.target:
        raise invalid("a link runs from one note to another")
    ident = new_id("l")

    def work(tx: Transaction) -> None:
        notesdb.link_insert(tx, id=ident, source=body.source, target=body.target, kind=body.kind or "see also")
        record(tx, user, "linked to " + body.target, body.source)

    db.client.transaction(work)
    return {"row": {"id": ident}}


@router.delete("/links/{ident}")
def delete_link(db: Db, ident: str) -> dict[str, Any]:
    try:
        notesdb.link_delete(db.client, id=ident)
    except NoRow:
        raise missing("link", ident) from None
    return {"deleted": ident}
