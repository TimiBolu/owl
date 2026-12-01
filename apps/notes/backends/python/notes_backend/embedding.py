"""A note's text as a vector of 64 numbers, the same in every backend.

Owl stores and searches vectors and does not make them. A real app would
ask an embedding model. This stands in for one with nothing to install:
each word adds one, signed, at a place chosen by its hash. The rule is
spelled out in apps/notes/README.md, and all four backends must agree on
it to the last digit.
"""

from __future__ import annotations

import math
import re

PLACES = 64
STOP_WORDS = frozenset(
    "the and of to in is it for on with a an that this are be as at by or so then into after how what does who".split()
)
_WORD = re.compile(r"[a-z0-9]+")
# Only the 26 ASCII letters are lowered, so that every language does the same.
_LOWER_ASCII = {code: code + 32 for code in range(ord("A"), ord("Z") + 1)}


def embed(text: str) -> list[float] | None:
    """The vector for `text`, or None when it has no words that count."""
    vector = [0.0] * PLACES
    for word in _WORD.findall(text.translate(_LOWER_ASCII)):
        if len(word) < 2 or word in STOP_WORDS:
            continue
        hashed = _fnv1a(word.encode("ascii"))
        vector[hashed % PLACES] += 1.0 if hashed & 0x80000000 == 0 else -1.0
    length = math.sqrt(sum(x * x for x in vector))
    if length == 0:
        return None
    return [round(x / length, 6) for x in vector]


def embed_note(title: str, body: str, tags: list[str]) -> list[float] | None:
    """A note is about its title, its body and its tags."""
    return embed(" ".join([title, body, " ".join(tags)]))


def _fnv1a(data: bytes) -> int:
    """FNV-1a, 32 bits."""
    hashed = 2166136261
    for byte in data:
        hashed = ((hashed ^ byte) * 16777619) & 0xFFFFFFFF
    return hashed
