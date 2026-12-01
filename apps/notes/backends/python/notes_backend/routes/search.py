"""Search: by meaning, through the vector index, and by the words."""

from __future__ import annotations

from typing import Annotated, Any

from fastapi import APIRouter, Query

from ..database import Db
from ..embedding import embed
from ..errors import invalid
from ..inputs import Search

router = APIRouter()


@router.get("/search")
def search(db: Db, asked: Annotated[Search, Query()]) -> dict[str, Any]:
    if not asked.q:
        raise invalid("say what to search for")
    vector = embed(asked.q)
    meaning = []
    # Words that carry nothing make no vector, and there is then nothing
    # to search by meaning for.
    if vector is not None:
        if asked.notebook:
            meaning = db.run("search_in_notebook", {"q": vector, "k": asked.k, "notebook": asked.notebook})
        else:
            meaning = db.run("search_all", {"q": vector, "k": asked.k})
    words = db.run("search_words", {"pattern": "%" + asked.q + "%", "k": asked.k})
    return {"query": asked.q, "meaning": meaning, "words": words}
