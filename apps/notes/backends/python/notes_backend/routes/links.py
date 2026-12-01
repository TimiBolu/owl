"""Links from one note to another."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends

from ..database import Db, Step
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

    def work(step: Step) -> None:
        step.run("link_insert", {"id": ident, "source": body.source, "target": body.target, "kind": body.kind or "see also"})
        record(step, user, "linked to " + body.target, body.source)

    db.transaction(work)
    return {"row": {"id": ident}}


@router.delete("/links/{ident}")
def delete_link(db: Db, ident: str) -> dict[str, Any]:
    if not db.run("link_delete", {"id": ident}):
        raise missing("link", ident)
    return {"deleted": ident}
