"""The test client opens a session again when the server has closed it.

A server may end a session at any time; the next request that carries the
old session's id is answered 404, and the protocol then asks the client to
open a new session and send its request again. A client that asserts on
that 404 instead breaks whatever it was doing, however long after the
session was opened. The cases here stand in for such a server: the real
one closes a session only after minutes, which a unit test cannot wait for.
"""

from __future__ import annotations

import http.server
import json
import pathlib
import sys
import threading
from typing import cast

import pytest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "tests" / "e2e"))

from support import Mcp  # pyright: ignore[reportMissingImports]

CLOSED = "Not Found: Session not found"


class Fake(http.server.ThreadingHTTPServer):
    """A server that speaks just enough of the HTTP face for `Mcp`.

    `drop` closes the first session once its handshake is over, the way a
    server does after a while, and leaves the next one alone; `stay_closed`
    closes every session for good. `refuse` answers everything with 401,
    which is another refusal and not a closed session.
    """

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.address = f"127.0.0.1:{self.server_port}"
        self.lock = threading.Lock()
        self.opened = 0
        self.requests: list[tuple[str | None, str | None]] = []
        self.live: str | None = None
        self.drop = False
        self.stay_closed = False
        self.refuse = False
        self.payload: dict = {"outcome": "served"}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *arguments: object) -> None:
        del format, arguments

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        message = json.loads(self.rfile.read(length) or b"{}")
        method = message.get("method")
        held = self.headers.get("Mcp-Session-Id")
        fake = cast(Fake, self.server)
        with fake.lock:
            fake.requests.append((method, held))
            if fake.refuse:
                self.answer(401, "Unauthorized", text="")
                return
            if method == "initialize":
                fake.opened += 1
                if not fake.stay_closed:
                    fake.live = f"s-{fake.opened}"
                self.answer(
                    200,
                    "text/event-stream",
                    message={
                        "jsonrpc": "2.0",
                        "id": message["id"],
                        "result": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "serverInfo": {"name": "fake", "version": "0"},
                        },
                    },
                    session=f"s-{fake.opened}",
                )
                return
            if held is None or held != fake.live:
                self.answer(404, "text/plain", text=CLOSED)
                return
            if method == "notifications/initialized":
                if fake.drop:
                    # The way a server ends a session after a while: once.
                    fake.live = None
                    fake.drop = False
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.answer(
                200,
                "text/event-stream",
                message={
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "content": [{"type": "text", "text": json.dumps(fake.payload)}],
                        "isError": False,
                    },
                },
            )

    def answer(
        self,
        status: int,
        content_type: str,
        *,
        message: dict | None = None,
        text: str = "",
        session: str | None = None,
    ) -> None:
        body = f"data: {json.dumps(message)}\n\n".encode() if message is not None else text.encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        if session is not None:
            self.send_header("Mcp-Session-Id", session)
        self.end_headers()
        self.wfile.write(body)


@pytest.fixture()
def fake():
    server = Fake()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield server
    server.shutdown()
    server.server_close()
    thread.join(timeout=5)


def test_a_session_the_server_closed_is_opened_again_and_the_request_sent_once_more(fake: Fake):
    """The request after a closed session is answered, through a new session."""
    fake.drop = True
    client = Mcp(fake.address)
    assert client.call("describe", {}) == {"outcome": "served"}
    assert fake.requests == [
        ("initialize", None),
        ("notifications/initialized", "s-1"),
        ("tools/call", "s-1"),
        ("initialize", None),
        ("notifications/initialized", "s-2"),
        ("tools/call", "s-2"),
    ], "the request was sent again on a new session, and only once"


def test_a_session_that_stays_closed_fails_as_before_and_is_opened_only_once(fake: Fake):
    """A 404 that the new session does not lift is still the caller's
    assertion, and opening again is not retried until it loops."""
    fake.stay_closed = True
    client = Mcp(fake.address)
    with pytest.raises(AssertionError, match="Session not found"):
        client.call("describe", {})
    assert fake.opened == 2


def test_another_refusal_is_not_a_closed_session(fake: Fake):
    """A 401 is not a closed session: nothing is opened again for it."""
    fake.refuse = True
    with pytest.raises(AssertionError):
        Mcp(fake.address)
    assert fake.requests == [("initialize", None)]
