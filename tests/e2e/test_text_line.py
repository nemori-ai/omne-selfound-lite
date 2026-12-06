"""End-to-end tests for the text line.

These drive the real daemon over streamable HTTP with a standard-library MCP
client: no in-process shortcuts, no fakes. Each test names the promise it
pins so a regression in the daemon, the commit path or the face shows up
here.
"""

from __future__ import annotations

import http.client
import json
import os
import pathlib
import subprocess

import pytest

REPO = pathlib.Path(__file__).resolve().parents[2]
BINARY = REPO / "rust" / "target" / "debug" / "engramd"

TOKENS = {
    "token-a": {"tenant": "tenant-a", "subject": "agent-a", "verbs": ["read", "write"]},
    "token-a-read": {"tenant": "tenant-a", "subject": "agent-a", "verbs": ["read"]},
    "token-b": {"tenant": "tenant-b", "subject": "agent-b", "verbs": ["read", "write"]},
}


def build_binary() -> None:
    if BINARY.exists():
        return
    subprocess.run(
        ["cargo", "build", "--quiet", "-p", "engramd"],
        cwd=REPO / "rust",
        check=True,
    )


class Daemon:
    def __init__(self, data_root: pathlib.Path, extra_env: dict[str, str] | None = None):
        env = os.environ.copy()
        env.update(
            {
                "ENGRAM_DATA_ROOT": str(data_root),
                "ENGRAM_BIND": "127.0.0.1:0",
                "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
            }
        )
        env.update(extra_env or {})
        self.process = subprocess.Popen(
            [str(BINARY)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        stdout = self.process.stdout
        assert stdout is not None, "stdout is piped"
        line = stdout.readline().strip()
        if not line.startswith("LISTENING "):
            stderr = self.process.stderr
            assert stderr is not None, "stderr is piped"
            stderr = stderr.read()
            self.process.kill()
            raise RuntimeError(f"the daemon did not start: {line!r} {stderr!r}")
        self.address = line.split(" ", 1)[1]

    def stop(self) -> None:
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()


class Mcp:
    """The smallest MCP client that can hold a session over HTTP."""

    def __init__(self, address: str, token: str | None = "token-a"):
        host, port = address.rsplit(":", 1)
        self.host = host
        self.port = int(port)
        self.token = token
        self.session: str | None = None
        self.next_id = 1
        self.initialize()

    def _post(self, payload: dict, *, auth: bool = True) -> tuple[int, dict, str]:
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "Connection": "close",
        }
        if auth and self.token is not None:
            headers["Authorization"] = f"Bearer {self.token}"
        if self.session:
            headers["Mcp-Session-Id"] = self.session
            headers["MCP-Protocol-Version"] = "2025-06-18"
        connection = http.client.HTTPConnection(self.host, self.port, timeout=10)
        connection.request("POST", "/mcp", body=json.dumps(payload), headers=headers)
        response = connection.getresponse()
        body = response.read().decode()
        response_headers = {key.lower(): value for key, value in response.getheaders()}
        connection.close()
        return response.status, response_headers, body

    @staticmethod
    def _message(body: str) -> dict:
        if body.lstrip().startswith("{"):
            return json.loads(body)
        messages = [
            json.loads(line[5:].strip()) for line in body.splitlines() if line.startswith("data: {")
        ]
        assert messages, f"no message in {body!r}"
        return messages[-1]

    def initialize(self) -> None:
        status, headers, body = self._post(
            {
                "jsonrpc": "2.0",
                "id": self.next_id,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "e2e", "version": "0"},
                },
            }
        )
        self.next_id += 1
        assert status == 200, body
        self.session = headers.get("mcp-session-id")
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def tools(self) -> list[dict]:
        status, _, body = self._post({"jsonrpc": "2.0", "id": self.next_id, "method": "tools/list"})
        self.next_id += 1
        assert status == 200, body
        return self._message(body)["result"]["tools"]

    def call_raw(self, name: str, arguments: dict) -> tuple[bool, dict]:
        """Return (is_error, payload)."""
        status, _, body = self._post(
            {
                "jsonrpc": "2.0",
                "id": self.next_id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
        )
        self.next_id += 1
        assert status == 200, body
        result = self._message(body)["result"]
        payload = json.loads(result["content"][0]["text"])
        return bool(result.get("isError")), payload

    def call(self, name: str, arguments: dict) -> dict:
        is_error, payload = self.call_raw(name, arguments)
        assert not is_error, f"{name} refused: {payload}"
        return payload


@pytest.fixture()
def daemon(tmp_path: pathlib.Path):
    build_binary()
    server = Daemon(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


def test_tools_list_exposes_the_text_tools(client):
    names = [tool["name"] for tool in client.tools()]
    assert names == ["text_write", "text_append", "text_read", "item_list"]
    for tool in client.tools():
        assert tool["inputSchema"]["type"] == "object"
        assert "$defs" not in json.dumps(tool["inputSchema"])


def test_write_then_read_without_any_declaration(client):
    written = client.call("text_write", {"path": "notes/a.md", "body": "hello"})
    assert written["outcome"] == "applied"
    receipt = written["receipt"]
    assert receipt["version"] == 1
    assert receipt["position"] == 1

    read = client.call("text_read", {"path": "notes/a.md"})
    assert read["outcome"] == "served"
    assert read["item"]["body"] == "hello"
    assert read["item"]["version"] == 1


def test_missing_path_reads_as_not_found(client):
    read = client.call("text_read", {"path": "notes/none.md"})
    assert read == {"outcome": "not_found", "path": "notes/none.md"}


def test_overwrite_append_and_version_conflict(client):
    client.call("text_write", {"path": "notes/a.md", "body": "one"})
    overwritten = client.call("text_write", {"path": "notes/a.md", "body": "two"})
    assert overwritten["receipt"]["version"] == 2

    stale = client.call("text_write", {"path": "notes/a.md", "body": "three", "based_on": 1})
    assert stale["outcome"] == "rejected"
    assert stale["violations"][0]["code"] == "version_conflict"
    assert client.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "two"

    appended = client.call("text_append", {"path": "notes/a.md", "addition": "!"})
    assert appended["receipt"]["version"] == 3
    assert client.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "two!"


def test_position_token_reads_your_own_write_and_future_token_is_refused(client):
    receipt = client.call("text_write", {"path": "notes/a.md", "body": "hello"})["receipt"]
    read = client.call("text_read", {"path": "notes/a.md", "at_least": receipt["position"]})
    assert read["outcome"] == "served"

    future = client.call("text_read", {"path": "notes/a.md", "at_least": 99})
    assert future == {"outcome": "not_caught_up", "watermark": receipt["position"], "requested": 99}


def test_listing_is_bounded_and_pages_with_next(client):
    for name in ["a", "b", "c", "d", "e"]:
        client.call("text_write", {"path": f"notes/{name}.md", "body": name})
    first = client.call("item_list", {"prefix": "notes/", "limit": 2})
    assert [item["path"] for item in first["items"]] == ["notes/a.md", "notes/b.md"]
    assert first["total"] == 5
    assert first["partial"] is True
    second = client.call("item_list", {"prefix": "notes/", "limit": 2, "cursor": first["next"]})
    assert [item["path"] for item in second["items"]] == ["notes/c.md", "notes/d.md"]
    last = client.call("item_list", {"prefix": "notes/", "limit": 2, "cursor": second["next"]})
    assert [item["path"] for item in last["items"]] == ["notes/e.md"]
    assert last["partial"] is False
    assert "next" not in last


def test_limit_above_the_ceiling_is_named_not_truncated(client):
    is_error, payload = client.call_raw("item_list", {"limit": 201})
    assert is_error
    assert payload["code"] == "limit_too_large"


def test_body_limit_is_named_not_truncated(tmp_path):
    build_binary()
    small = Daemon(tmp_path, {"ENGRAM_TEXT_BODY_BYTES": "4"})
    try:
        client = Mcp(small.address)
        is_error, payload = client.call_raw("text_write", {"path": "notes/a.md", "body": "12345"})
        assert not is_error, payload  # writes report through the submit result
        assert payload["outcome"] == "rejected"
        assert payload["violations"][0]["code"] == "body_too_large"
        assert client.call("text_read", {"path": "notes/a.md"})["outcome"] == "not_found"
    finally:
        small.stop()


def test_same_operation_id_replays_and_a_different_request_conflicts(client):
    first = client.call(
        "text_write", {"path": "notes/a.md", "body": "hello", "operation_id": "op-1"}
    )
    assert first["outcome"] == "applied"
    replay = client.call(
        "text_write", {"path": "notes/a.md", "body": "hello", "operation_id": "op-1"}
    )
    assert replay["outcome"] == "replayed"
    assert replay["receipt"]["position"] == first["receipt"]["position"]

    conflict = client.call(
        "text_write", {"path": "notes/a.md", "body": "other", "operation_id": "op-1"}
    )
    assert conflict["outcome"] == "conflict"
    assert conflict["code"] == "invalid_request"
    assert client.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "hello"


def test_restart_reads_the_same_text_back(tmp_path):
    build_binary()
    first = Daemon(tmp_path)
    try:
        client = Mcp(first.address)
        client.call("text_write", {"path": "notes/a.md", "body": "persisted"})
        client.call("text_write", {"path": "notes/b.md", "body": "second"})
    finally:
        first.stop()

    second = Daemon(tmp_path)
    try:
        client = Mcp(second.address)
        read = client.call("text_read", {"path": "notes/a.md"})
        assert read["item"]["body"] == "persisted"
        assert read["item"]["version"] == 1
        continued = client.call("text_write", {"path": "notes/c.md", "body": "third"})
        assert continued["receipt"]["position"] == 3
    finally:
        second.stop()


def test_a_torn_tail_is_truncated_across_a_restart(tmp_path):
    build_binary()
    first = Daemon(tmp_path)
    try:
        client = Mcp(first.address)
        client.call("text_write", {"path": "notes/a.md", "body": "one"})
        client.call("text_write", {"path": "notes/b.md", "body": "two"})
    finally:
        first.stop()

    log = tmp_path / "tenant-a" / "log.jsonl"
    with log.open("ab") as handle:
        handle.write(b'{"position":3,"operation_id":null')

    second = Daemon(tmp_path)
    try:
        client = Mcp(second.address)
        assert client.call("text_read", {"path": "notes/b.md"})["item"]["body"] == "two"
        resumed = client.call("text_write", {"path": "notes/c.md", "body": "three"})
        assert resumed["receipt"]["position"] == 3
    finally:
        second.stop()


def test_tenants_cannot_see_or_overwrite_each_other(daemon):
    a = Mcp(daemon.address, token="token-a")
    b = Mcp(daemon.address, token="token-b")
    a.call("text_write", {"path": "notes/a.md", "body": "tenant-a text"})
    b.call("text_write", {"path": "notes/a.md", "body": "tenant-b text"})
    assert a.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "tenant-a text"
    assert b.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "tenant-b text"
    b_list = b.call("item_list", {"prefix": "notes/"})
    assert b_list["total"] == 1


def test_verbs_and_tokens_are_enforced_at_the_face(daemon):
    write_only_missing = Mcp(daemon.address, token="not-a-token")
    is_error, payload = write_only_missing.call_raw("text_read", {"path": "notes/a.md"})
    assert is_error
    assert payload["code"] == "no_grant"

    reader = Mcp(daemon.address, token="token-a-read")
    is_error, payload = reader.call_raw("text_write", {"path": "notes/a.md", "body": "x"})
    assert is_error
    assert payload["code"] == "no_grant"
    assert reader.call("text_read", {"path": "notes/a.md"})["outcome"] == "not_found"

    anonymous = Mcp(daemon.address, token=None)
    is_error, payload = anonymous.call_raw("text_read", {"path": "notes/a.md"})
    assert is_error
    assert payload["code"] == "no_grant"


def test_every_result_is_a_named_outcome(client):
    """C11: no empty success. Every branch seen here names itself."""
    outcomes = set()
    outcomes.add(client.call("text_read", {"path": "notes/none.md"})["outcome"])
    client.call("text_write", {"path": "notes/a.md", "body": "x"})
    outcomes.add(client.call("text_read", {"path": "notes/a.md"})["outcome"])
    outcomes.add(client.call("item_list", {"prefix": "notes/"})["outcome"])
    assert outcomes == {"served", "not_found"}
