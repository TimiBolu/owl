"""Notebooks, and the people who own them."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Depends

from ..database import Db
from ..errors import invalid, missing
from ..ids import new_id
from ..inputs import NewNotebook, User, body_as

router = APIRouter()


@router.get("/users")
def users(db: Db) -> dict[str, Any]:
    return {"rows": db.run("users")}


@router.get("/notebooks")
def notebooks(db: Db) -> dict[str, Any]:
    return {"rows": db.run("notebooks")}


@router.post("/notebooks", status_code=201)
def create_notebook(db: Db, user: User, body: Annotated[NewNotebook, Depends(body_as(NewNotebook))]) -> dict[str, Any]:
    if not body.name:
        raise invalid("a notebook needs a name")
    rows = db.run("notebook_insert", {"id": new_id("nb"), "name": body.name, "owner": user, "parent": body.parent})
    return {"row": rows[0]}


@router.delete("/notebooks/{ident}")
def delete_notebook(db: Db, ident: str) -> dict[str, Any]:
    # Owl refuses while a note or a notebook still refers to it, and its
    # words for that are passed on.
    if not db.run("notebook_delete", {"id": ident}):
        raise missing("notebook", ident)
    return {"deleted": ident}
