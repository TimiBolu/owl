"""What the driver raises."""

from __future__ import annotations

from typing import Any


class OwlError(Exception):
    """A failure reported by the server, unchanged.

    `status` is the HTTP status of the answer. `code` says what kind of
    failure it is: "conflict", "rejected", "parse_error", "invalid_request",
    "read_only", "over_budget", "no_such_transaction", "stale_replica",
    "unauthorized", "not_found" or "internal". `message` is the server's account of it.
    `problem` is the same failure as data a program can act on, when the
    server sent one, and None otherwise. `resent` is whether the request
    was sent more than once before this answer came.
    """

    resent = False

    def __init__(self, status: int, code: str, message: str, problem: Any = None) -> None:
        super().__init__(f"owl: {message} ({code})")
        self.status = status
        self.code = code
        self.message = message
        self.problem = problem

    @property
    def is_conflict(self) -> bool:
        """Whether this is a commit refused because another commit changed
        a document the transaction wrote. Nothing was applied, and running
        the transaction again from the start is the remedy."""
        return self.code == "conflict"

    @property
    def is_stale(self) -> bool:
        """Whether this is a query refused because the server has not yet
        reached the commit asked for with `min_lsn`. Nothing was run.
        Asking again a little later, or asking the writer, is the remedy."""
        return self.code == "stale_replica"


class OwlUnreachable(OwlError):
    """The server could not be reached, or did not answer in time.

    No answer came back, so `status` is 0. `code` is "owl_unreachable".
    The request may or may not have been carried out.
    """

    def __init__(self, url: str, reason: object) -> None:
        super().__init__(0, "owl_unreachable", f"the Owl server at {url} did not answer: {reason}")
        self.url = url
