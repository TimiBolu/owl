"""Kept-alive connections to one server, shared safely between threads.

A connection is used by one thread at a time: a thread takes one out,
makes its request, and puts it back. Idle connections wait in a stack, so
the most recently used one is taken first and the rest age out.
"""

from __future__ import annotations

import http.client
import select
import socket
import threading


class Pool:
    def __init__(self, scheme: str, host: str, port: int | None, timeout: float, max_idle: int) -> None:
        self._connect = http.client.HTTPSConnection if scheme == "https" else http.client.HTTPConnection
        self._host, self._port, self._timeout = host, port, timeout
        self._max_idle = max_idle
        self._idle: list[http.client.HTTPConnection] = []
        self._lock = threading.Lock()

    def take(self) -> tuple[http.client.HTTPConnection, bool]:
        """A connection, and whether it has been used before."""
        while True:
            with self._lock:
                connection = self._idle.pop() if self._idle else None
            if connection is None:
                return self._connect(self._host, self._port, timeout=self._timeout), False
            if _dropped(connection.sock):
                connection.close()
                continue
            return connection, True

    def give(self, connection: http.client.HTTPConnection) -> None:
        with self._lock:
            if len(self._idle) < self._max_idle:
                self._idle.append(connection)
                return
        connection.close()

    def close(self, for_good: bool = False) -> None:
        """Close the idle connections. `for_good` also closes each one
        still in use when it is given back."""
        with self._lock:
            idle, self._idle = self._idle, []
            if for_good:
                self._max_idle = 0
        for connection in idle:
            connection.close()


def _dropped(sock: socket.socket | None) -> bool:
    """Whether an idle connection is no longer usable.

    Nothing should arrive on a connection between requests, so one that
    can be read from has been closed by the server or holds stray bytes.
    """
    if sock is None:
        return True
    try:
        if hasattr(select, "poll"):
            poller = select.poll()
            poller.register(sock, select.POLLIN)
            return bool(poller.poll(0))
        return bool(select.select([sock], [], [], 0)[0])
    except (OSError, ValueError):
        return True
