"""Notebooks, and the people who own them."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends
from owl_client import NoRow

from .. import notesdb
from ..database import Db
from ..errors import invalid, missing
from ..ids import new_id
from ..inputs import NewNotebook, User, body_as

router = APIRouter()


@router.get("/users")
def users(db: Db) -> dict[str, Any]:
    return {"rows": notesdb.users(db.client)}


@router.get("/notebooks")
def notebooks(db: Db) -> dict[str, Any]:
    return {"rows": notesdb.notebooks(db.client)}


@router.post("/notebooks", status_code=201)
def create_notebook(db: Db, user: User, body: Annotated[NewNotebook, Depends(body_as(NewNotebook))]) -> dict[str, Any]:
    if not body.name:
        raise invalid("a notebook needs a name")
    return {"row": notesdb.notebook_insert(db.client, id=new_id("nb"), name=body.name, owner=user, parent=body.parent)}


@router.delete("/notebooks/{ident}")
def delete_notebook(db: Db, ident: str) -> dict[str, Any]:
    # Owl refuses while a note or a notebook still refers to it, and its
    # words for that are passed on.
    try:
        notesdb.notebook_delete(db.client, id=ident)
    except NoRow:
        raise missing("notebook", ident) from None
    return {"deleted": ident}
