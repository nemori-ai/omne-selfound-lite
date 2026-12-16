"""The ninth run's identities on a real daemon: every request authenticated,
identities issued and revoked while it runs.

C2: an identity issued with `engramd identity issue` while the daemon runs
is known within a second and a bit; a revoked one is refused on the next
request; a file that stops parsing leaves the identities in force.
C3: opening a session, listing the tools, calling one and the content
endpoint all need a credential; without one the answer is a bare 401.
"""

from __future__ import annotations

import http.client
import json
import os
import pathlib
import subprocess
import time

import pytest
from support import BINARY, TOOLS, Mcp, build_binary

HANDSHAKE = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "e2e", "version": "0"},
    },
}


def post(
    address: str, path: str, payload: dict | None, token: str | None, method: str = "POST"
) -> tuple[int, dict]:
    host, port = address.rsplit(":", 1)
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    body = None if payload is None else json.dumps(payload)
    connection.request(method, path, body=body, headers=headers)
    response = connection.getresponse()
    response.read()
    found = {key.lower(): value for key, value in response.getheaders()}
    connection.close()
    return response.status, found


class HomeDaemon:
    """An engramd started from a home directory, the way an operator runs it."""

    def __init__(self, home: pathlib.Path):
        build_binary()
        self.env = {
            "PATH": os.environ["PATH"],
            "ENGRAM_HOME": str(home),
            "ENGRAM_BIND": "127.0.0.1:0",
        }
        self.process = subprocess.Popen(
            [str(BINARY)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=self.env
        )
        stdout = self.process.stdout
        assert stdout is not None
        line = stdout.readline().strip()
        assert line.startswith("LISTENING "), line
        self.address = line.split(" ", 1)[1]

    def run(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(BINARY), *arguments],
            capture_output=True,
            text=True,
            env=self.env,
            timeout=30,
            check=False,
        )

    def stop(self) -> str:
        self.process.terminate()
        _, stderr = self.process.communicate(timeout=10)
        return stderr


@pytest.fixture()
def home_daemon(tmp_path):
    daemon = HomeDaemon(tmp_path / "home")
    yield daemon
    if daemon.process.poll() is None:
        daemon.stop()


def eventually(check, seconds: float = 4.0) -> bool:
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if check():
            return True
        time.sleep(0.2)
    return check()


def test_every_request_needs_a_credential(home_daemon):
    """C3: initialize, list and content without a credential are a bare 401."""
    owner = home_daemon.run("token").stdout.strip()
    for token in (None, "not-a-token"):
        status, headers = post(home_daemon.address, "/mcp", HANDSHAKE, token)
        assert status == 401, (token, status)
        assert headers.get("www-authenticate") == "Bearer"
        status, _ = post(
            home_daemon.address, "/mcp", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, token
        )
        assert status == 401
        status, _ = post(
            home_daemon.address, "/content/sha256:" + "0" * 64, None, token, method="GET"
        )
        assert status == 401
        status, _ = post(
            home_daemon.address,
            "/content/uploads",
            {"digest": "sha256:" + "0" * 64, "size": 1},
            token,
        )
        assert status == 401
    client = Mcp(home_daemon.address, owner)
    assert len(client.tools()) == len(TOOLS)
    assert client.call("text_read", {"path": "none.md"})["outcome"] == "not_found"


def test_an_identity_issued_while_running_is_known_and_a_revoked_one_is_refused(home_daemon):
    """C2: issue, use, revoke, without a restart."""
    home_daemon.run("token")
    issued = home_daemon.run(
        "identity",
        "issue",
        "--name",
        "helper",
        "--tenant",
        "default",
        "--principal",
        "helper",
        "--kind",
        "agent",
        "--grant",
        "read@tenant",
        "--grant",
        "write@tenant",
    )
    assert issued.returncode == 0, issued.stderr
    secret = issued.stdout.strip()
    assert len(secret) == 36
    assert eventually(lambda: post(home_daemon.address, "/mcp", HANDSHAKE, secret)[0] == 200)
    helper = Mcp(home_daemon.address, secret)
    assert (
        helper.call("text_write", {"path": "notes/a.md", "body": "from the helper"})["outcome"]
        == "applied"
    )

    listed = home_daemon.run("identity", "list")
    assert listed.returncode == 0
    assert "helper\tdefault\thelper\tagent" in listed.stdout
    assert secret not in listed.stdout

    extra = home_daemon.run("identity", "revoke", "helper", "now")
    assert extra.returncode != 0 and "usage" in extra.stderr, "a revoke names one identity"
    revoked = home_daemon.run("identity", "revoke", "helper")
    assert revoked.returncode == 0, revoked.stderr
    assert eventually(lambda: post(home_daemon.address, "/mcp", HANDSHAKE, secret)[0] == 401)
    call = {
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {"name": "text_read", "arguments": {"path": "notes/a.md"}},
    }
    assert post(home_daemon.address, "/mcp", call, secret)[0] == 401, (
        "the session it held is refused too"
    )


def test_a_broken_identity_file_leaves_the_identities_in_force(home_daemon, tmp_path):
    """C2: a file that stops parsing is reported and changes nothing."""
    owner = home_daemon.run("token").stdout.strip()
    assert post(home_daemon.address, "/mcp", HANDSHAKE, owner)[0] == 200
    time.sleep(1.1)
    (tmp_path / "home" / "tokens.json").write_text("{not json", encoding="utf-8")
    time.sleep(1.2)
    assert post(home_daemon.address, "/mcp", HANDSHAKE, owner)[0] == 200
    stderr = home_daemon.stop()
    assert "was not read again, the identities in force stay" in stderr
    assert owner not in stderr
