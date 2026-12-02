"""Search: by meaning, through the vector index, and by the words."""

from __future__ import annotations

from collections.abc import Sequence
from typing import Annotated, Any

from fastapi import APIRouter, Query

from .. import notesdb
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
    # The search inside a notebook gives rows of the same fields.
    meaning: Sequence[notesdb.SearchAllRow] = []
    # Words that carry nothing make no vector, and there is then nothing
    # to search by meaning for.
    if vector is not None:
        if asked.notebook:
            meaning = notesdb.search_in_notebook(db.client, q=vector, k=asked.k, notebook=asked.notebook)
        else:
            meaning = notesdb.search_all(db.client, q=vector, k=asked.k)
    words = notesdb.search_words(db.client, pattern="%" + asked.q + "%", k=asked.k)
    return {"query": asked.q, "meaning": meaning, "words": words}
