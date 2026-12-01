"""What a request carries: who is asking, its JSON body, its parameters.

The contract is forgiving about values. Text is trimmed, and a value of
the wrong kind where text was expected counts as no text, so that the
answer is the route's own "a note needs a title" and not a type error. A
number that cannot be read falls back to its default. The types here do
that as the values are read, so the routes work with clean ones.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from typing import Annotated, Any, TypeVar

from fastapi import Depends, Header, Request
from pydantic import AfterValidator, BaseModel, BeforeValidator

from .errors import invalid

M = TypeVar("M", bound=BaseModel)


def text_of(value: Any) -> str:
    return value.strip() if isinstance(value, str) else ""


def whole(value: Any, default: int, least: int, most: int) -> int:
    """`value` as a whole number kept within `least` and `most`, or
    `default` when it is not a number."""
    try:
        number = int(value)
    except (TypeError, ValueError, OverflowError):
        return default
    return max(least, min(most, number))


def _texts(value: Any) -> list[str]:
    if not isinstance(value, list):
        return []
    return [text for text in map(text_of, value) if text]


Text = Annotated[str, BeforeValidator(text_of)]
"""Trimmed text. Anything that is not text is the empty text."""

TextOrAbsent = Annotated[str | None, BeforeValidator(lambda value: None if value is None else text_of(value))]
"""As Text, but an absent or null value stays None: it means "leave it"."""

Texts = Annotated[list[str], BeforeValidator(_texts)]
"""A list of trimmed texts, with the empty ones dropped."""

Filter = Annotated[str | None, AfterValidator(lambda value: value or None)]
"""A filter that is not applied when it is absent or empty."""


def Whole(default: int, least: int, most: int) -> Any:
    """A whole number within bounds, `default` when it cannot be read."""
    return Annotated[int, BeforeValidator(lambda value: whole(value, default, least, most))]


# ------------------------------------------------------------------ bodies


class NewNotebook(BaseModel):
    name: Text = ""
    # An id, passed on as it came. Owl says so if it is not one.
    parent: Any = None


class NewNote(BaseModel):
    title: Text = ""
    body: Text = ""
    notebook: Text = ""
    tags: Texts = []
    checklist: Texts = []


class NoteChanges(BaseModel):
    title: TextOrAbsent = None
    body: TextOrAbsent = None
    # An id, passed on as it came. Owl says so if it is not one.
    notebook: Any = None


class TagChange(BaseModel):
    add: Text = ""
    remove: Text = ""


class ChecklistChange(BaseModel):
    add: Text = ""
    # The place of an item, counted from one.
    toggle: Annotated[int | None, BeforeValidator(lambda value: None if value is None else whole(value, 0, 1, 10000))] = None


class NewLink(BaseModel):
    source: Text = ""
    target: Text = ""
    kind: Text = ""


class ConsoleQuery(BaseModel):
    query: Text = ""


# -------------------------------------------------------- query parameters


class NoteFilters(BaseModel):
    notebook: Filter = None
    tag: Filter = None
    author: Filter = None
    pinned: Annotated[bool | None, BeforeValidator(lambda value: None if value in (None, "") else value == "true")] = None
    offset: Whole(0, 0, 100000) = 0
    limit: Whole(20, 1, 100) = 20


class GraphDepth(BaseModel):
    depth: Whole(3, 1, 10) = 3


class Search(BaseModel):
    q: Text = ""
    k: Whole(5, 1, 50) = 5
    notebook: Filter = None


class FeedLength(BaseModel):
    limit: Whole(20, 1, 200) = 20


# ------------------------------------------------------------ dependencies


async def json_object(request: Request) -> dict[str, Any]:
    """The request's body as a JSON object. No body is an empty object.

    The body is read here and not by FastAPI, which would refuse an empty
    body, and a body sent without a JSON content type, before a route's own
    checks could give their answers.
    """
    raw = await request.body()
    try:
        body = json.loads(raw) if raw else {}
    except ValueError:
        body = None
    if not isinstance(body, dict):
        raise invalid("the body is not a JSON object")
    return body


def body_as(model: type[M]) -> Callable[..., M]:
    """A dependency that gives the request's body as a `model`."""

    async def dependency(body: Annotated[dict[str, Any], Depends(json_object)]) -> M:
        return model.model_validate(body)

    return dependency


async def _current_user(x_user: Annotated[str | None, Header()] = None) -> str:
    return x_user or "ada"


User = Annotated[str, Depends(_current_user)]
"""The id of the person acting: the X-User header, `ada` if absent."""
