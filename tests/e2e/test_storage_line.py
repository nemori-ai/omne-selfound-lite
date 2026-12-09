"""End-to-end tests for the storage line: ports, backends and what survives them.

Every test drives the real daemon over HTTP on real files. The expected
values of the data-directory tests were recorded by the programs of earlier
runs and are checked in next to the directories those programs wrote; none
of them comes from this program's own output.
"""

from __future__ import annotations

import json
import shutil
import socket
import time

import pytest
from support import (
    FIXTURES,
    OLD_DIRECTORIES,
    Daemon,
    Mcp,
    build_binary,
    log_digests,
    replay_recorded_reads,
)


@pytest.mark.parametrize("name", OLD_DIRECTORIES)
def test_an_old_data_directory_reads_back_as_recorded(tmp_path, name):
    """C13, S-9: every recorded read answers the same and no log byte changes.

    Guards I-52: a log written by an earlier program is read as it is. A
    program that rewrote old lines, folded them differently or lost a version
    turns this red: by the digests, or by the first read that differs.
    """
    build_binary()
    fixture = FIXTURES / name
    data = tmp_path / "data"
    shutil.copytree(fixture / "data", data)
    recorded = json.loads((fixture / "digests.json").read_text())["log_sha256"]
    assert log_digests(data) == recorded, "the fixture itself is not what was recorded"
    reads = json.loads((fixture / "reads.json").read_text())
    assert len(reads) >= 50, "the recording is too thin to prove anything"

    server = Daemon(data)
    try:
        assert replay_recorded_reads(server.address, reads) == []
    finally:
        server.stop()
    assert log_digests(data) == recorded, "serving reads changed a log"

    # A second start, now from whatever checkpoint the first one left.
    server = Daemon(data)
    try:
        assert replay_recorded_reads(server.address, reads[:10]) == []
    finally:
        server.stop()
    assert log_digests(data) == recorded, "a restart changed a log"


def send_and_hang_up(address: str, session: str, arguments: dict, linger: float) -> None:
    """Send one `text_write` on a raw connection and close it without reading."""
    payload = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {"name": "text_write", "arguments": arguments},
        }
    ).encode()
    host, port = address.rsplit(":", 1)
    raw = socket.create_connection((host, int(port)))
    try:
        raw.sendall(
            (
                f"POST /mcp HTTP/1.1\r\nHost: {address}\r\n"
                "Content-Type: application/json\r\n"
                "Accept: application/json, text/event-stream\r\n"
                "Authorization: Bearer token-a\r\n"
                f"Mcp-Session-Id: {session}\r\n"
                "MCP-Protocol-Version: 2025-06-18\r\n"
                f"Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n"
            ).encode()
            + payload
        )
        time.sleep(linger)
    finally:
        raw.close()


@pytest.mark.parametrize(
    ("body", "linger"),
    [("sent, then the line dropped", 0.0), ("z" * 1_000_000, 0.03)],
    ids=["hang up at once", "hang up 30 ms into a 1 MB write"],
)
def test_a_request_that_hangs_up_leaves_no_half_commit(tmp_path, body, linger):
    """C8, S-5: a write whose client hangs up is committed whole or not at all.

    The client closes the connection without reading the answer, then asks
    again under the same operation id. A request the server took is on the
    books: the second ask is `replayed` with the receipt of the first. One
    that never arrived is simply `applied` now. Either way the item has one
    version and the log one record for it. A commit that stops half-way when
    its request is dropped, or one that runs twice, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path)
    log = tmp_path / "tenant-a" / "log.jsonl"
    try:
        session = Mcp(server.address)
        for round_number in range(1, 4):
            arguments = {
                "path": f"cut/{round_number}.md",
                "body": body,
                "operation_id": f"op-cut-{round_number}",
            }
            assert session.session is not None
            send_and_hang_up(server.address, session.session, arguments, linger)
            # Give a request that arrived the time to commit.
            arrived = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and not arrived:
                arrived = log.exists() and len(log.read_bytes().splitlines()) >= round_number
                time.sleep(0.02)

            again = Mcp(server.address).call("text_write", arguments)
            assert again["outcome"] == ("replayed" if arrived else "applied"), again
            assert again["receipt"]["position"] == round_number
            assert again["receipt"]["version"] == 1
            history = session.call("item_history", {"path": arguments["path"]})
            assert history["total"] == 1, history
            read = session.call("text_read", {"path": arguments["path"]})
            assert read["item"]["body"] == body
            assert len(log.read_bytes().splitlines()) == round_number
            # And once more: now it is certainly on the books.
            third = Mcp(server.address).call("text_write", arguments)
            assert third["outcome"] == "replayed", third
            assert third["receipt"] == again["receipt"]
    finally:
        server.stop()
