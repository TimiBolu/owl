"""Ids for the rows the backend makes."""

from __future__ import annotations

import random
import time

_DIGITS = "0123456789abcdefghijklmnopqrstuvwxyz"


def new_id(prefix: str) -> str:
    """`prefix`, then the time in milliseconds in base 36, then four random
    base 36 characters. Ids made later sort later."""
    stamp = int(time.time() * 1000)
    out = ""
    while stamp:
        stamp, digit = divmod(stamp, 36)
        out = _DIGITS[digit] + out
    return prefix + out + "".join(random.choice(_DIGITS) for _ in range(4))
