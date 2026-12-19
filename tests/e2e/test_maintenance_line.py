"""End-to-end: a tenant under maintenance is not served, and its neighbour is.

C15 on a real daemon over real files, on the composition under test. The
mark is put in the place the tenant's log keeps it and the daemon is
started again: a marked tenant answers every write, read and erasure with
`maintenance` and the reason the mark carries, on the tool face and on the
content endpoint, while another tenant's writes and reads are served. Once
the mark is taken away the tenant is served again.
"""

from __future__ import annotations

import json
import pathlib
import sqlite3

import uploads
from support import COMPOSITION, Daemon, Mcp, build_binary, composition_env

REASON = "reclaim stopped: the baseline is recorded"
BYTES = b"maintenance-line content bytes"


def put_mark(data_root: pathlib.Path, tenant: str, reason: str) -> None:
    if COMPOSITION == "file":
        (data_root / tenant / "log.maintenance").write_text(
            json.dumps({"reason": reason}), encoding="utf-8"
        )
        return
    connection = sqlite3.connect(data_root / "engram.db", timeout=5)
    try:
        connection.execute(
            "INSERT OR REPLACE INTO maintenance(tenant, reason) VALUES(?, ?)", (tenant, reason)
        )
        connection.commit()
    finally:
        connection.close()


def take_mark_away(data_root: pathlib.Path, tenant: str) -> None:
    if COMPOSITION == "file":
        (data_root / tenant / "log.maintenance").unlink(missing_ok=True)
        return
    connection = sqlite3.connect(data_root / "engram.db", timeout=5)
    try:
        connection.execute("DELETE FROM maintenance WHERE tenant = ?", (tenant,))
        connection.commit()
    finally:
        connection.close()


def start(data_root: pathlib.Path) -> Daemon:
    build_binary()
    return Daemon(data_root, composition_env(data_root, COMPOSITION))


def test_a_marked_tenant_is_not_served_and_another_is(tmp_path):
    """The mark survives a restart; write, read and erase are refused with
    `maintenance` and the reason; another tenant is served; taking the mark
    away serves the tenant again."""
    data_root = tmp_path / "data"
    daemon = start(data_root)
    try:
        a = Mcp(daemon.address, "token-a")
        b = Mcp(daemon.address, "token-b")
        kept = a.call("text_write", {"path": "notes/a.md", "body": "a note"})["receipt"]
        theirs = b.call("text_write", {"path": "notes/b.md", "body": "b note"})["receipt"]
    finally:
        daemon.stop()

    put_mark(data_root, "tenant-a", REASON)
    daemon = start(data_root)
    try:
        a = Mcp(daemon.address, "token-a")
        b = Mcp(daemon.address, "token-b")
        for tool, arguments in (
            ("text_write", {"path": "notes/a.md", "body": "again"}),
            ("text_read", {"item_id": kept["item_id"]}),
            ("item_erase", {"item_id": kept["item_id"]}),
        ):
            is_error, payload = a.call_raw(tool, arguments)
            assert is_error, f"{tool} was served under a maintenance mark: {payload}"
            assert payload["code"] == "maintenance", (tool, payload)
            assert REASON in payload["message"], (tool, payload)

        # The content endpoint answers the same way: a read, a whole put and
        # the start of an upload in parts.
        digest = uploads.digest_of(BYTES)
        for status, body in (
            uploads.call(daemon.address, "GET", f"/content/{digest}"),
            uploads.call(daemon.address, "PUT", f"/content/{digest}", body=BYTES),
            uploads.call(
                daemon.address,
                "POST",
                "/content/uploads",
                body=json.dumps({"digest": digest, "size": len(BYTES)}).encode(),
                headers={"Content-Type": "application/json"},
            ),
        ):
            assert status == 503, (status, body)
            error = uploads.error_of(body)
            assert error["code"] == "maintenance", error
            assert REASON in error["message"], error
        status, body = uploads.call(
            daemon.address, "PUT", f"/content/{digest}", body=BYTES, token="token-b"
        )
        assert status == 201, (status, body)

        assert (
            b.call("text_write", {"path": "notes/b.md", "body": "b again"})["outcome"] == "applied"
        )
        read = b.call("text_read", {"item_id": theirs["item_id"]})
        assert read["item"]["body"] == "b again"
    finally:
        daemon.stop()

    take_mark_away(data_root, "tenant-a")
    daemon = start(data_root)
    try:
        a = Mcp(daemon.address, "token-a")
        read = a.call("text_read", {"item_id": kept["item_id"]})
        assert read["item"]["body"] == "a note"
        assert (
            a.call("text_write", {"path": "notes/a.md", "body": "served again"})["outcome"]
            == "applied"
        )
    finally:
        daemon.stop()
