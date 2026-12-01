"""Starts a real owl-server for a test, on a free port over an empty database."""

from __future__ import annotations

import os
import socket
import subprocess
import tempfile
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


class ServerCase(unittest.TestCase):
    """A test with its own server at `self.url` and a client `self.db`."""

    SCHEMA = ""

    def setUp(self) -> None:
        binary = server_binary()
        if binary is None:
            self.skipTest("no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN")
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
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
        self.addCleanup(server.wait)
        self.addCleanup(server.kill)
        self.url = "http://" + address
        self.db = Client(self.url, TOKEN)
        self.addCleanup(self.db.close)
        deadline = time.monotonic() + 15
        while True:
            try:
                self.db.health()
                break
            except OwlError:
                if time.monotonic() > deadline:
                    self.fail("owl-server did not come up")
                time.sleep(0.02)
        if self.SCHEMA:
            self.db.script(self.SCHEMA)
