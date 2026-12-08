"""The client and its transactions."""

from __future__ import annotations

import http.client
import json
import threading
import time
import uuid
from collections.abc import Callable, Mapping, Sequence
from typing import Any, TypeVar
from urllib.parse import quote, urlsplit

from ._http import Pool
from .errors import OwlError, OwlUnreachable

Params = Mapping[str, Any]
"""The values of a query's $name parameters."""

Row = dict[str, Any]
"""One result row: field names to values, in the order the query asked for
them. A whole number is an int, any other number a float, a timestamp
RFC 3339 text, and a reference the id of the document it points at."""

Document = Mapping[str, Any]
"""A document to insert. A reference is given as the id it points at and a
timestamp as RFC 3339 text."""

T = TypeVar("T")

# How long to wait before sending a write again: 50 ms, 200 ms, then four
# times longer each time, up to two seconds.
_FIRST_PAUSE, _LONGEST_PAUSE = 0.05, 2.0


class _Place:
    """One server: its address, the path its address ends with, and the
    connections kept open to it."""

    def __init__(self, url: str, timeout: float, max_idle: int) -> None:
        parts = urlsplit(url)
        if parts.scheme not in ("http", "https") or not parts.hostname:
            raise ValueError(f"not an http or https address: {url!r}")
        self.url = url.rstrip("/")
        self.prefix = parts.path.rstrip("/")
        self.pool = Pool(parts.scheme, parts.hostname, parts.port, timeout, max_idle)


class Client:
    """Talks to one owl-server.

    A client is safe to share between threads. It keeps connections open
    and reuses them, one request on a connection at a time. Call `close`,
    or use the client in a `with` block, to drop them.
    """

    def __init__(
        self,
        url: str,
        token: str | None = None,
        *,
        transaction_attempts: int = 3,
        write_retries: int = 2,
        timeout: float = 30.0,
        max_idle_connections: int = 16,
        database: str | None = None,
        servers: Sequence[str] = (),
        follow_writer: bool = True,
    ) -> None:
        """`url` is the server's address, such as "http://127.0.0.1:7878".
        `token` is sent as the bearer token on every request.
        `transaction_attempts` is how many times `transaction` runs its
        function before giving up on a conflict. `write_retries` is how many
        more times a write is sent when no answer to it came back; 0 turns
        that off. `timeout` is how many
        seconds to wait on the server, for a connection or for an answer.
        `max_idle_connections` is how many open connections are kept
        between requests; more are opened when more threads ask at once.

        `database` names one database of a server that holds many: every
        request then goes to `/v1/db/{database}/...`. Without it the
        client talks to the server's own database.

        `servers` are the addresses of the other servers of a database
        kept in an object store: its standby and its readers. When the
        server at `url` stops being the writer, the client asks them who
        the writer is now and goes there: see `find_writer`.
        `follow_writer` turns that off when False."""
        if transaction_attempts < 1:
            raise ValueError("transaction_attempts must be at least 1")
        if write_retries < 0:
            raise ValueError("write_retries must be 0 or more")
        self._timeout, self._max_idle = timeout, max_idle_connections
        self._place = _Place(url, timeout, max_idle_connections)
        self._place_lock = threading.Lock()
        self._servers = [server.rstrip("/") for server in servers]
        for server in self._servers:
            if urlsplit(server).scheme not in ("http", "https") or not urlsplit(server).hostname:
                raise ValueError(f"not an http or https address: {server!r}")
        self._follow_writer = follow_writer
        self._database = "" if database is None else "/v1/db/" + quote(database, safe="")
        if database is not None and not database:
            raise ValueError("database must be a name, or left out")
        self.transaction_attempts = transaction_attempts
        self.write_retries = write_retries
        self._headers = {"Accept": "application/json"}
        if token:
            self._headers["Authorization"] = "Bearer " + token
        self._last_lsn = 0
        self._lsn_lock = threading.Lock()

    def __enter__(self) -> Client:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def close(self) -> None:
        """Close the idle connections. The client can still be used after:
        it opens new ones."""
        self._place.pool.close()

    @property
    def url(self) -> str:
        """The address of the server the client talks to now. It is the one
        the client was made with until the client follows the writer to
        another."""
        return self._place.url

    @property
    def last_lsn(self) -> int:
        """The highest commit number this client has seen in an answer, 0
        before any. The server gives the number of the database's last
        commit with every answer to a statement or insert outside a
        transaction and to a commit, so after a write it is that write's
        commit or a later one. Give it as `min_lsn` to a query on another
        server to read what this client wrote."""
        with self._lsn_lock:
            return self._last_lsn

    # ------------------------------------------------------------ requests

    def health(self) -> dict[str, Any]:
        """The server's `{status, version}`. Raises if it cannot be reached."""
        return self._call("GET", "/v1/health")

    def query(
        self,
        text: str,
        params: Params | None = None,
        *,
        read_only: bool = False,
        max_ms: int | None = None,
        max_rows: int | None = None,
        min_lsn: int | None = None,
        reads: bool = False,
    ) -> list[Row]:
        """Run one OQL statement and return its rows.

        `read_only` refuses a statement that would write. `max_ms` and
        `max_rows` stop one that takes longer or reads more. `min_lsn`
        asks for an answer no older than that commit: a server that has not
        reached it answers with an error that has `is_stale`, and the
        client does not ask again by itself.

        If no answer comes back, the statement is sent again, up to
        `write_retries` more times. The server carries it out once however
        many times it arrives. A statement marked `read_only` is sent once:
        the server does not keep the answers to reads, so sending one again
        would only run it again.

        `reads` says the statement is known not to write, so it too is sent
        without a key and once. Unlike `read_only` it asks nothing of the
        server. The functions `owl_client.gen` writes use it for the
        queries the server said do not write."""
        return self._query(None, text, params, read_only, max_ms, max_rows, min_lsn, reads)

    def insert(self, collection: str, documents: Sequence[Document]) -> list[str]:
        """Add documents to a collection in one commit: all of them or, if
        any is refused, none. Returns the ids of the documents inserted.
        Like `query`, it is sent again if no answer comes back, and the
        documents are inserted once."""
        return self._insert(None, collection, documents)

    def script(self, source: str) -> dict[str, Any]:
        """Run an OQL script: schema declarations, functions and statements,
        in order. It is how a schema is created or changed. Returns the
        server's report of what it ran."""
        return self._call("POST", "/v1/script", {"source": source})

    def check(self, text: str) -> dict[str, Any]:
        """Say whether a statement would be accepted, without running it:
        `{ok: True, collection, writes, one, parameters, takes, gives}` or
        `{ok: False, problem}`. `takes` is each parameter with its type and
        `gives` each field of a row with its type, both as `{name, type}`
        with the type written as a schema declares one; `gives` is None
        when the rows cannot be told. `one` is whether it gives one row at
        most. A statement that would be refused is an answer here, not an
        exception."""
        return self._call("POST", "/v1/check", {"query": text}, again=True)

    def catalogue(self) -> dict[str, Any]:
        """What is in the database: collections, fields, relationships,
        indexes and functions."""
        return self._call("GET", "/v1/catalogue", again=True)

    def backup(self) -> dict[str, Any]:
        """Take a backup into the server's backup directory. Returns its
        `{name, bytes, files, committed_lsn}`."""
        return self._call("POST", "/v1/backups", {})

    def databases(self) -> list[dict[str, Any]]:
        """The databases of a server that holds many, as `{name, open}`,
        in order of name. It asks the server, whatever `database` the
        client was made with."""
        return self._call("GET", "/v1/db", server=True)["databases"]

    def create_database(self, name: str) -> bool:
        """Make the database `name` on a server that holds many, if it is
        not there. Returns whether it was made now. A client made with
        `database=name` then talks to it."""
        return self._call("PUT", "/v1/db/" + quote(name, safe=""), server=True)["created"]

    def delete_database(self, name: str) -> None:
        """Remove the database `name` and everything in it. The server
        refuses, with the code "in_use", while a request or an open
        transaction is using it."""
        self._call("DELETE", "/v1/db/" + quote(name, safe=""), server=True)

    def find_writer(self) -> bool:
        """Ask who the writer is now, and go there. Returns whether the
        client moved to another server.

        A database kept in an object store has one writer, and a standby
        takes its place when it stops. The server the client talks to is
        asked first, then each of `servers`, and the first that names a
        writer with an address is believed. The client calls this by
        itself when its server refuses a request because it is no longer
        the writer, or cannot be reached; the request is then sent to the
        new writer if it can be sent again safely. A read can, and so can
        a write with a key: the key is kept in the same commit as the
        write, so the new writer has it if it has the write, and makes
        the write once either way. A script or a statement in a
        transaction has no key: its failure goes to the caller, and the
        next request goes to the new writer."""
        return self._find_writer(self._place, ask_it=True)

    # -------------------------------------------------------- transactions

    def begin(self) -> Transaction:
        """Open a transaction. Prefer `transaction`, which commits, rolls
        back and retries for you. A transaction left untouched for longer
        than the server's idle time is rolled back by the server."""
        # Opening one writes nothing: if this server cannot be reached and
        # another is the writer, it is opened there. One the lost server
        # did open is rolled back by it when left idle.
        opened = self._call("POST", "/v1/transactions", {}, again=True)
        return Transaction(self, opened["transaction"])

    def transaction(self, work: Callable[[Transaction], T]) -> T:
        """Run `work` in a transaction, commit it, and return what `work`
        returned.

        If `work` raises, the transaction is rolled back and the exception
        raised again. If the commit is refused because another commit
        changed a document this one wrote, `work` is run again in a new
        transaction, so it must read what it needs afresh each time and
        must not do anything outside the database that cannot be repeated.
        The same is done when the commit had to be sent again and the
        server answers that it was never made. After `transaction_attempts`
        attempts the failure is raised."""
        attempt = 1
        while True:
            tx = self.begin()
            try:
                result = work(tx)
            except BaseException:
                try:
                    tx.rollback()
                except OwlError:
                    pass  # The work's error is the one worth reporting.
                raise
            try:
                tx.commit()
                return result
            except OwlError as error:
                not_made = error.is_conflict or (error.resent and error.code == "no_such_transaction")
                if not not_made or attempt >= self.transaction_attempts:
                    raise
            attempt += 1

    # ------------------------------------------------------------ plumbing

    def _query(
        self,
        transaction: int | None,
        text: str,
        params: Params | None,
        read_only: bool,
        max_ms: int | None,
        max_rows: int | None,
        min_lsn: int | None = None,
        reads: bool = False,
    ) -> list[Row]:
        body: dict[str, Any] = {"query": text}
        if params:
            body["params"] = params
        if transaction is not None:
            body["transaction"] = transaction
        if read_only:
            body["read_only"] = True
        if max_ms is not None:
            body["max_ms"] = max_ms
        if max_rows is not None:
            body["max_rows"] = max_rows
        if min_lsn is not None:
            body["min_lsn"] = min_lsn
        # A read is not kept by the server, so a key would not stop it
        # running again. Without read_only, and not known to read, the
        # statement may be a write.
        keyed = transaction is None and not read_only and not reads
        alone = transaction is None
        return self._call("POST", "/v1/query", body, keyed=keyed, again=alone and not keyed, moves=alone)["rows"]

    def _insert(self, transaction: int | None, collection: str, documents: Sequence[Document]) -> list[str]:
        body: dict[str, Any] = {"collection": collection, "documents": list(documents)}
        if transaction is not None:
            body["transaction"] = transaction
        alone = transaction is None
        return self._call("POST", "/v1/insert", body, keyed=alone, moves=alone)["ids"]

    def _call(
        self, method: str, path: str, body: Any = None, *,
        keyed: bool = False, again: bool = False, moves: bool = True, server: bool = False,
    ) -> Any:
        """One request. Returns the JSON the server answered with, or
        raises its failure.

        A `keyed` request carries a new idempotency key, which makes it
        safe to send again: the server carries out a write once for a key
        and gives the same answer each time. The server refuses a key on a
        statement inside a transaction and on a script.

        `again` says the request writes nothing, so it may be sent to
        another server when this one cannot be reached. A `keyed` one
        may too: the new writer knows the key if it has the write. `moves` says it
        may be sent to another server when this one refuses it for not
        being the writer: nothing was done, so any request may, except
        one in a transaction, which lives on the server that opened it.

        The commit number in an answer, when there is one, is remembered
        for `last_lsn`."""
        headers = dict(self._headers)
        retries = 0
        if keyed:
            headers["Idempotency-Key"] = uuid.uuid4().hex
            retries = self.write_retries
        payload = None
        if body is not None:
            # NaN and infinity are not JSON, and the server would refuse them.
            payload = json.dumps(body, allow_nan=False, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"
        # `server` is a request about the server's databases, not of one.
        if self._database and not server:
            path = self._database + path[len("/v1"):]
        place = self._place
        try:
            status, content, resent = self._exchange(place, method, path, payload, headers, retries)
        except OwlUnreachable:
            # Another server may know of a new writer. A request that is
            # safe to send again goes there now: one that writes nothing,
            # or a write with a key. Any other goes to the caller.
            if not (self._follow_writer and self._find_writer(place, ask_it=False) and (again or keyed)):
                raise
            status, content, _ = self._exchange(self._place, method, path, payload, headers, retries)
            # Sent more than once: a commit the new writer does not know
            # of was not made, as after any commit sent again.
            resent = True
        failure = _failure(status, content) if status >= 300 else None
        if failure is not None and failure.code == "lease_lapsed" and moves and self._follow_writer:
            # Refused before anything was done, by a server that was the
            # writer and no longer is.
            if self._find_writer(place, ask_it=True):
                status, content, resent = self._exchange(self._place, method, path, payload, headers, retries)
                failure = _failure(status, content) if status >= 300 else None
        if failure is not None:
            failure.resent = resent
            raise failure
        try:
            # A dict keeps the order of the text, so a row's fields stay in
            # the order the server wrote them.
            answer = json.loads(content) if content else None
        except ValueError as error:
            raise OwlError(status, "internal", f"the server's answer is not JSON: {error}") from None
        lsn = answer.get("lsn") if isinstance(answer, dict) else None
        if isinstance(lsn, int):
            with self._lsn_lock:
                if lsn > self._last_lsn:
                    self._last_lsn = lsn
        return answer

    def _find_writer(self, place: _Place, ask_it: bool) -> bool:
        """Move from `place` to the writer, if a server names another.
        Whether the client is now somewhere else than `place`."""
        with self._place_lock:
            if self._place is not place:
                return True  # Another thread has moved the client already.
            asked = ([place.url] if ask_it else []) + [server for server in self._servers if server != place.url]
            for server in asked:
                address = self._writer_named_by(server)
                if address and address != place.url:
                    self._place = _Place(address, self._timeout, self._max_idle)
                    place.pool.close(for_good=True)
                    return True
            return False

    def _writer_named_by(self, server: str) -> str | None:
        """The address `server` gives for the writer, or None if it cannot
        be asked or names none."""
        try:
            asked = _Place(server, self._timeout, 0)
            headers = dict(self._headers)
            status, content, _ = self._exchange(asked, "GET", self._database + "/writer" if self._database else "/v1/writer", None, headers)
            address = json.loads(content).get("address") if status == 200 else None
        except (OwlError, ValueError, AttributeError):
            return None
        if not isinstance(address, str) or not address:
            return None
        try:
            _Place(address, self._timeout, 0)
        except ValueError:
            return None
        return address.rstrip("/")

    def _exchange(
        self, place: _Place, method: str, path: str, payload: bytes | None, headers: dict[str, str],
        retries: int = 0,
    ) -> tuple[int, bytes, bool]:
        """Send a request and return the status and body of the answer, and
        whether the request had to be sent more than once.

        Only a failure to get an answer is tried again, and only `retries`
        times, which is above 0 only for a request with an idempotency
        key. An answer is returned whatever its status."""
        retried = False
        failures = 0
        while True:
            connection, reused = place.pool.take()
            try:
                connection.request(method, place.prefix + path, body=payload, headers=headers)
                response = connection.getresponse()
                content = response.read()
            except (OSError, http.client.HTTPException) as error:
                connection.close()
                # The server may close a kept connection just as it is used
                # again. A read is safe to ask a second time, at once.
                if reused and method == "GET" and not retried:
                    retried = True
                    continue
                # A write may have been carried out before the connection
                # went. With a key it is safe to send again after a pause,
                # and the server runs it once. Without one the failure
                # goes to the caller.
                if failures < retries:
                    time.sleep(min(_FIRST_PAUSE * 4 ** failures, _LONGEST_PAUSE))
                    failures += 1
                    continue
                raise OwlUnreachable(place.url, error) from error
            except BaseException:
                connection.close()
                raise
            if response.will_close:
                connection.close()
            else:
                place.pool.give(connection)
            return response.status, content, retried or failures > 0


class Transaction:
    """An open transaction. What it writes is seen by nobody else until it
    commits. It is not safe for use by several threads at once."""

    def __init__(self, client: Client, id: int) -> None:
        self._client = client
        self.id = id
        self._done = False

    def query(
        self,
        text: str,
        params: Params | None = None,
        *,
        read_only: bool = False,
        max_ms: int | None = None,
        max_rows: int | None = None,
        min_lsn: int | None = None,
        reads: bool = False,
    ) -> list[Row]:
        """Run one statement inside the transaction. The options are those
        of the client's `query`."""
        return self._client._query(self.id, text, params, read_only, max_ms, max_rows, min_lsn, reads)

    def insert(self, collection: str, documents: Sequence[Document]) -> list[str]:
        """Add documents inside the transaction."""
        return self._client._insert(self.id, collection, documents)

    def commit(self) -> None:
        """Apply everything the transaction wrote, or nothing. Either way
        the transaction is over. If the error raised has `is_conflict`, run
        the work again in a new transaction.

        If no answer comes back, the commit is sent again, up to the
        client's `write_retries` more times, and is made once. If the
        answer to one sent again is the error `no_such_transaction`, the
        commit was not made and nothing was applied: run the work again in
        a new transaction."""
        if self._done:
            raise RuntimeError("the transaction is already over")
        self._done = True
        self._client._call("POST", f"/v1/transactions/{self.id}/commit", {}, keyed=True, moves=False)

    def rollback(self) -> None:
        """Abandon the transaction. Calling it after `commit` or a second
        time does nothing, so it can go in a `finally`."""
        if self._done:
            return
        self._done = True
        self._client._call("POST", f"/v1/transactions/{self.id}/rollback", {}, moves=False)


def _failure(status: int, content: bytes) -> OwlError:
    try:
        error = json.loads(content)["error"]
        code, message = error["code"], error["message"]
        if isinstance(code, str) and isinstance(message, str):
            return OwlError(status, code, message, error.get("problem"))
    except (ValueError, KeyError, TypeError, AttributeError):
        pass
    # Not one of the server's own failures: a proxy, or a request the
    # server could not read.
    text = content.decode("utf-8", "replace").strip()
    code = "internal" if status >= 500 else "invalid_request"
    return OwlError(status, code, text or http.client.responses.get(status, f"HTTP {status}"))
