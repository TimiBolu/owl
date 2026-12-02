"""Starts a real owl-server for a test, on a free port over an empty database."""

from __future__ import annotations

import http.client
import http.server
import os
import socket
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path

from owl_client import Client, OwlError

TOKEN = "test-token"
REPOSITORY = Path(__file__).resolve().parents[3]


def server_binary() -> str | None:
    """The server from OWL_SERVER_BIN, or from this repository's target directory."""
    named = os.environ.get("OWL_SERVER_BIN")
    if named:
        return named
    for profile in ("release", "debug"):
        candidate = REPOSITORY / "target" / profile / "owl-server"
        if candidate.is_file():
            return str(candidate)
    return None


def free_address() -> str:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return "127.0.0.1:%d" % listener.getsockname()[1]


def start(case: unittest.TestCase, schema: str = "") -> Client:
    """A server of its own for `case`, over an empty database that holds
    `schema`, and a client for it. Both are gone when the test ends."""
    binary = server_binary()
    if binary is None:
        case.skipTest("no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN")
    folder = tempfile.TemporaryDirectory()
    case.addCleanup(folder.cleanup)
    address = free_address()
    server = subprocess.Popen([
        binary,
        "--data", os.path.join(folder.name, "db.owl"),
        "--listen", address,
        "--token", TOKEN,
        "--max-gib", "1",
        "--transaction-idle-seconds", "1",
        "--backup-dir", os.path.join(folder.name, "backups"),
    ], stdout=subprocess.DEVNULL)
    case.addCleanup(server.wait)
    case.addCleanup(server.kill)
    db = Client("http://" + address, TOKEN)
    case.addCleanup(db.close)
    deadline = time.monotonic() + 15
    while True:
        try:
            db.health()
            break
        except OwlError:
            if time.monotonic() > deadline:
                case.fail("owl-server did not come up")
            time.sleep(0.02)
    if schema:
        db.script(schema)
    return db


class ServerCase(unittest.TestCase):
    """A test with its own server at `self.url` and a client `self.db`."""

    SCHEMA = ""

    def setUp(self) -> None:
        self.db = start(self, self.SCHEMA)
        self.url = self.db.url


class LossyProxy:
    """Stands between a client and the server at `self.url`. It passes each
    request on and the answer back, keeps what it saw in `self.requests`
    as (method, path, idempotency key), loses the answers it is told to
    with `lose`, and keeps back the ones it is told to with `delay`."""

    def __init__(self, upstream: str) -> None:
        self.requests: list[tuple[str, str, str | None]] = []
        self._host = upstream.removeprefix("http://")
        self._ending, self._times, self._instead = "", 0, None
        self._late_ending, self._late_times, self._late_by = "", 0, 0.0
        self._closed = threading.Event()
        self._lock = threading.Lock()
        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                proxy._handle(self)

            do_POST = do_GET

            def log_message(self, *args: object) -> None:
                pass

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = "http://127.0.0.1:%d" % self._server.server_address[1]
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def lose(self, ending: str, times: int = 1, instead: str | None = None) -> None:
        """The next `times` requests whose path ends with `ending` reach the
        server, and the connection is then closed with no answer sent. With
        `instead`, the server is sent that ending in place of `ending`."""
        with self._lock:
            self._ending, self._times, self._instead = ending, times, instead

    def delay(self, ending: str, seconds: float, times: int = 1) -> None:
        """The next `times` requests whose path ends with `ending` reach the
        server at once, and the answer is kept back for `seconds` before it
        is sent on: long enough, for a client with a shorter `timeout`, to
        give up waiting for it."""
        with self._lock:
            self._late_ending, self._late_times, self._late_by = ending, times, seconds

    def close(self) -> None:
        self._closed.set()
        self._server.shutdown()
        self._server.server_close()

    def _handle(self, request: http.server.BaseHTTPRequestHandler) -> None:
        body = request.rfile.read(int(request.headers.get("Content-Length", 0)))
        path, lost, late = request.path, False, 0.0
        with self._lock:
            self.requests.append((request.command, path, request.headers.get("Idempotency-Key")))
            if self._late_times > 0 and path.endswith(self._late_ending):
                self._late_times -= 1
                late = self._late_by
            if self._times > 0 and path.endswith(self._ending):
                self._times -= 1
                lost = True
                if self._instead is not None:
                    path = path[: len(path) - len(self._ending)] + self._instead
        dropped = ["host", "content-length", "connection"]
        if path != request.path:
            dropped.append("idempotency-key")  # It belongs to the request this one replaces.
        headers = {name: value for name, value in request.headers.items() if name.lower() not in dropped}
        upstream = http.client.HTTPConnection(self._host, timeout=30)
        try:
            upstream.request(request.command, path, body=body or None, headers=headers)
            answer = upstream.getresponse()
            content = answer.read()
        finally:
            upstream.close()
        request.close_connection = True
        if lost:
            return
        if late:
            # The server has answered by now: only the client is kept waiting.
            self._closed.wait(late)
        try:
            request.send_response(answer.status)
            for name in ("Content-Type", "Idempotent-Replayed"):
                if answer.headers.get(name):
                    request.send_header(name, answer.headers[name])
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
        except OSError:
            if not late:
                raise
            # Whoever asked has stopped waiting and closed the connection.
