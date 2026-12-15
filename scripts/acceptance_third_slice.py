#!/usr/bin/env python3
"""End-to-end acceptance for the third slice: move, delete and versions.

Starts the real daemon in temporary directories and proves C1 through C15 of
the slice's spec over the real MCP face and content endpoint; C16 runs the
first and second slices' acceptance scripts unchanged. Each criterion
prints one PASS/FAIL line with the evidence that decided it. A criterion
whose tool call is refused counts as FAIL with the refusal as evidence, so
one missing capability does not hide the others. Exit code 0 only when
every criterion passes.

Usage:
    python3 scripts/acceptance_third_slice.py
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile
from collections.abc import Callable

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import TOOLS, Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

FAILURES: list[str] = []
NEW_TOOLS = {"item_move", "item_delete", "item_history"}


def check(name: str, condition: bool, detail: str) -> None:
    print(f"{name:<4} {'PASS' if condition else 'FAIL'}  {detail}")
    if not condition:
        FAILURES.append(name)


def criterion(name: str, body: Callable[[], tuple[bool, str]]) -> None:
    """Run one criterion; an unexpected refusal or error is its evidence."""
    try:
        condition, detail = body()
    except (AssertionError, KeyError, IndexError, TypeError) as error:
        condition, detail = False, f"{type(error).__name__}: {error}"
    check(name, condition, detail)


def digest_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def content_call(daemon: Daemon, method: str, digest: str, body: bytes | None = None):
    import http.client

    host, port = daemon.address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    connection.request(
        method, f"/content/{digest}", body=body, headers={"Authorization": "Bearer token-a"}
    )
    response = connection.getresponse()
    data = response.read()
    connection.close()
    return response.status, data


def write(client: Mcp, path: str, body: str) -> dict:
    result = client.call("text_write", {"path": path, "body": body})
    assert result["outcome"] == "applied", result
    return result["receipt"]


def register(daemon: Daemon, client: Mcp, path: str, data: bytes) -> dict:
    content_call(daemon, "PUT", digest_of(data), data)
    result = client.call(
        "media_write",
        {
            "path": path,
            "media_type": "application/octet-stream",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    assert result["outcome"] == "applied", result
    return result["receipt"]


def rejected(result: dict) -> str | None:
    if result.get("outcome") != "rejected":
        return None
    return result["violations"][0]["code"]


def refusal(client: Mcp, tool: str, arguments: dict) -> str | None:
    is_error, payload = client.call_raw(tool, arguments)
    return payload.get("code") if is_error else None


def item_criteria(daemon: Daemon, root: pathlib.Path) -> None:
    client = Mcp(daemon.address)
    log = root / "tenant-a" / "log.jsonl"

    def c1() -> tuple[bool, str]:
        text = write(client, "inbox/a.md", "a body, héllo")
        moved = client.call("item_move", {"from": "inbox/a.md", "to": "notes/a.md"})
        assert moved["outcome"] == "applied", moved
        old = client.call("text_read", {"path": "inbox/a.md"})
        new = client.call("text_read", {"path": "notes/a.md"})
        listed = [item["path"] for item in client.call("item_list", {"prefix": "inbox/"})["items"]]
        media = register(daemon, client, "inbox/m.bin", b"some media bytes")
        moved_media = client.call("item_move", {"from": "inbox/m.bin", "to": "media/m.bin"})
        stat = client.call("media_stat", {"path": "media/m.bin"})
        ok = (
            old["outcome"] == "not_found"
            and new["item"]["item_id"] == text["item_id"]
            and new["item"]["version"] == 2
            and new["item"]["body"] == "a body, héllo"
            and listed == []
            and moved_media["outcome"] == "applied"
            and stat["item"]["item_id"] == media["item_id"]
            and stat["item"]["digest"] == digest_of(b"some media bytes")
        )
        return ok, "text and media keep their item id and value; version 2; old path empty"

    def c2() -> tuple[bool, str]:
        write(client, "c2/x.md", "x")
        y = write(client, "c2/y.md", "y")
        occupied = client.call("item_move", {"from": "c2/x.md", "to": "c2/y.md"})
        missing = client.call("item_move", {"from": "c2/none.md", "to": "c2/z.md"})
        stale = client.call("item_move", {"from": "c2/x.md", "to": "c2/z.md", "based_on": 9})
        still = client.call("text_read", {"path": "c2/y.md"})
        codes = (rejected(occupied), rejected(missing), rejected(stale))
        ok = codes == ("path_occupied", "not_found", "version_conflict") and (
            still["item"]["item_id"],
            still["item"]["version"],
        ) == (y["item_id"], 1)
        return ok, f"refusals {codes}; both items unchanged"

    def c3() -> tuple[bool, str]:
        gone = write(client, "c3/a.md", "to be deleted")
        write(client, "c3/b.md", "stays")
        before = client.call("item_list", {"prefix": "c3/"})["total"]
        deleted = client.call("item_delete", {"path": "c3/a.md"})
        after = client.call("item_list", {"prefix": "c3/"})
        read = client.call("text_read", {"path": "c3/a.md"})
        again = write(client, "c3/a.md", "a new item on the freed path")
        missing = client.call("item_delete", {"path": "c3/none.md"})
        stale = client.call("item_delete", {"path": "c3/b.md", "based_on": 7})
        receipt = deleted["receipt"]
        ok = (
            deleted["outcome"] == "applied"
            and (receipt["item_id"], receipt["version"]) == (gone["item_id"], 2)
            and read["outcome"] == "not_found"
            and after["total"] == before - 1
            and "c3/a.md" not in [item["path"] for item in after["items"]]
            and again["item_id"] != gone["item_id"]
            and again["version"] == 1
            and (rejected(missing), rejected(stale)) == ("not_found", "version_conflict")
        )
        return (
            ok,
            f"tombstone version {receipt['version']}; total {before} -> {after['total']}; "
            "freed path reused",
        )

    def c4() -> tuple[bool, str]:
        receipt = write(client, "c4/a.md", "here")
        before = log.read_bytes()
        same = client.call("item_move", {"from": "c4/a.md", "to": "c4/a.md"})
        ok = (
            same.get("outcome") == "unchanged"
            and (same.get("item_id"), same.get("version")) == (receipt["item_id"], 1)
            and same.get("position") == receipt["position"]
            and log.read_bytes() == before
            and client.call("text_read", {"path": "c4/a.md"})["item"]["version"] == 1
        )
        return ok, f"outcome {same.get('outcome')}; log bytes unchanged"

    def c5() -> tuple[bool, str]:
        receipt = write(client, "c5/a.md", "one")
        client.call("text_append", {"path": "c5/a.md", "addition": " two"})
        client.call("item_move", {"from": "c5/a.md", "to": "c5/b.md"})
        client.call("item_delete", {"path": "c5/b.md"})
        history = client.call("item_history", {"item_id": receipt["item_id"]})
        changes = [entry["change"] for entry in history["entries"]]
        keys = {"version", "position", "change", "path", "initiated_by", "intent", "occurred_at"}
        kinds = {"actor_kind", "on_behalf_of"}
        ok = (
            changes == ["deleted", "moved", "written", "created"]
            and all(keys <= set(entry) <= keys | kinds for entry in history["entries"])
            and (history["latest_version"], history["deleted"]) == (4, True)
        )
        return ok, f"changes {changes}"

    def c6() -> tuple[bool, str]:
        receipt = write(client, "c6/a.md", "v1")
        for number in range(2, 8):
            write(client, "c6/a.md", f"v{number}")
        item = {"item_id": receipt["item_id"]}
        over = refusal(client, "item_history", {**item, "limit": 201})
        page = client.call("item_history", {**item, "limit": 3})
        write(client, "c6/a.md", "v8")
        seen = [entry["version"] for entry in page["entries"]]
        cursor = page["next"]
        while cursor is not None:
            page = client.call("item_history", {**item, "limit": 3, "cursor": cursor})
            seen += [entry["version"] for entry in page["entries"]]
            cursor = page.get("next")
        default = client.call("item_history", item)
        ok = (
            over == "limit_too_large"
            and seen == [7, 6, 5, 4, 3, 2, 1]
            and len(default["entries"]) == 8
        )
        return ok, f"pages {seen} with a write in between; 201 is {over}"

    def c7() -> tuple[bool, str]:
        receipt = write(client, "c7/a.md", "the first body")
        write(client, "c7/a.md", "the second body")
        address = {"item_id": receipt["item_id"], "version": 1}
        overwritten = client.call("text_read", address)
        client.call("item_move", {"from": "c7/a.md", "to": "c7/b.md"})
        after_move = client.call("text_read", address)
        client.call("item_delete", {"path": "c7/b.md"})
        after_delete = client.call("text_read", address)
        part = client.call("text_read", {**address, "start": 4, "end": 8})
        bodies = [r["item"]["body"] for r in (overwritten, after_move, after_delete)]
        ok = (
            bodies == ["the first body"] * 3
            and overwritten["item"]["path"] == "c7/a.md"
            and (after_delete["latest_version"], after_delete["deleted"]) == (4, True)
            and part["item"]["body"] == "first"
        )
        return ok, "version 1 reads back after an overwrite, a move and a delete"

    def c8() -> tuple[bool, str]:
        receipt = write(client, "c8/a.md", "body")
        client.call("item_delete", {"path": "c8/a.md"})
        item_id = receipt["item_id"]
        tombstone = client.call("text_read", {"item_id": item_id})
        at_tombstone = client.call("text_read", {"item_id": item_id, "version": 2})
        beyond = client.call("text_read", {"item_id": item_id, "version": 3})
        unknown = client.call("text_read", {"item_id": "no-such-item"})
        malformed = [
            refusal(client, "text_read", {"path": "c8/a.md", "item_id": item_id}),
            refusal(client, "text_read", {}),
            refusal(client, "text_read", {"path": "c8/a.md", "version": 1}),
        ]
        media = register(daemon, client, "c8/m.bin", b"c8 media")
        wrong = client.call("text_read", {"item_id": media["item_id"]})
        ok = (
            tombstone == at_tombstone
            and tombstone.get("outcome") == "deleted"
            and (tombstone.get("version"), tombstone.get("path")) == (2, "c8/a.md")
            and beyond["outcome"] == unknown["outcome"] == "not_found"
            and malformed == ["invalid_request"] * 3
            and wrong == {"outcome": "wrong_kind", "actual": "media"}
        )
        return ok, f"tombstone {tombstone.get('outcome')}; malformed {malformed}"

    def c9() -> tuple[bool, str]:
        write(client, "c9/a.md", "the quick brown fox jumps over the lazy dog")
        hit = client.call("search", {"query": "brown fox", "mode": "literal"})["hits"][0]
        write(client, "c9/a.md", "nothing of the kind is left here")
        cited = client.call(
            "text_read",
            {
                "item_id": hit["item_id"],
                "version": hit["version"],
                "start": hit["range"]["start"],
                "end": hit["range"]["end"],
            },
        )
        ok = (
            hit["snippet"]["text"] in cited["item"]["body"]
            and cited["latest_version"] > hit["version"]
        )
        return ok, f"hit at version {hit['version']} reads back; latest {cited['latest_version']}"

    def c10() -> tuple[bool, str]:
        old, new = b"old media bytes", b"new media bytes, longer"
        first = register(daemon, client, "c10/m.bin", old)
        register(daemon, client, "c10/m.bin", new)
        client.call("item_delete", {"path": "c10/m.bin"})
        address = {"item_id": first["item_id"], "version": 1}
        stat = client.call("media_stat", address)
        resolved = client.call("media_read", {**address, "start": 0, "end": len(old) - 1})
        status, data = content_call(daemon, "GET", resolved["digest"])
        ok = (
            stat["item"]["digest"] == digest_of(old)
            and stat["deleted"] is True
            and status == 200
            and digest_of(data) == digest_of(old)
        )
        return ok, "version 1 names and yields the old bytes after a replace and a delete"

    def c11() -> tuple[bool, str]:
        write(client, "c11/gone.md", "zebra needle")
        write(client, "c11/old/kept.md", "yak needle")
        client.call("item_delete", {"path": "c11/gone.md"})
        client.call("item_move", {"from": "c11/old/kept.md", "to": "c11/new/kept.md"})
        results = {}
        for mode in ("keyword", "literal"):
            zebra = client.call("search", {"query": "zebra", "mode": mode})
            yak = client.call("search", {"query": "yak", "mode": mode})
            results[mode] = (zebra["total"], [(h["path"], h["version"]) for h in yak["hits"]])
        old_prefix = client.call("search", {"query": "yak", "prefix": "c11/old/"})["total"]
        expected = (0, [("c11/new/kept.md", 2)])
        ok = results == {"keyword": expected, "literal": expected} and old_prefix == 0
        return ok, f"{results}; old prefix total {old_prefix}"

    def c14() -> tuple[bool, str]:
        tools = {tool["name"]: tool for tool in client.tools()}
        generated = subprocess.run(
            [
                "cargo",
                "run",
                "-q",
                "--manifest-path",
                str(REPO / "rust" / "Cargo.toml"),
                "-p",
                "contract-gen",
                "--",
                "--check",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        description = tools.get("item_delete", {}).get("description", "")
        ok = (
            len(tools) == len(TOOLS)
            and set(tools) >= NEW_TOOLS
            and generated.returncode == 0
            and "logical delete" in description
            and "not a purge" in description
        )
        return ok, f"{len(tools)} tools; contract-gen --check exit {generated.returncode}"

    def c15() -> tuple[bool, str]:
        write(client, "c15/a.md", "a")
        write(client, "c15/c.md", "c")
        first = client.call(
            "item_move", {"from": "c15/a.md", "to": "c15/b.md", "operation_id": "move-1"}
        )
        lines = len(log.read_text().splitlines())
        again = client.call(
            "item_move", {"from": "c15/a.md", "to": "c15/b.md", "operation_id": "move-1"}
        )
        other = client.call(
            "item_move", {"from": "c15/c.md", "to": "c15/d.md", "operation_id": "move-1"}
        )
        deleted = client.call("item_delete", {"path": "c15/b.md", "operation_id": "delete-1"})
        lines_after = len(log.read_text().splitlines())
        replayed = client.call("item_delete", {"path": "c15/b.md", "operation_id": "delete-1"})
        ok = (
            again.get("outcome") == "replayed"
            and again.get("receipt") == first.get("receipt")
            and other.get("outcome") == "conflict"
            and replayed.get("outcome") == "replayed"
            and replayed.get("receipt") == deleted.get("receipt")
            and len(log.read_text().splitlines()) == lines_after == lines + 1
        )
        return (
            ok,
            f"replays {again.get('outcome')}, {replayed.get('outcome')}; "
            f"reused id {other.get('outcome')}",
        )

    for name, body in (
        ("C1", c1),
        ("C2", c2),
        ("C3", c3),
        ("C4", c4),
        ("C5", c5),
        ("C6", c6),
        ("C7", c7),
        ("C8", c8),
        ("C9", c9),
        ("C10", c10),
        ("C11", c11),
        ("C14", c14),
        ("C15", c15),
    ):
        criterion(name, body)


def fold_criterion(root: pathlib.Path) -> None:
    """C12: lose the snapshot, or hand the daemon an older one; nothing changes."""

    def observe(item_id: str) -> tuple:
        server = Daemon(root)
        try:
            client = Mcp(server.address)
            history = client.call("item_history", {"item_id": item_id})
            bodies = [
                client.call("text_read", {"item_id": item_id, "version": entry["version"]})
                .get("item", {})
                .get("body")
                for entry in history["entries"]
            ]
            return history["entries"], bodies
        finally:
            server.stop()

    def c12() -> tuple[bool, str]:
        server = Daemon(root)
        try:
            client = Mcp(server.address)
            receipt = write(client, "c12/a.md", "one")
            client.call("text_append", {"path": "c12/a.md", "addition": " two"})
            client.call("item_move", {"from": "c12/a.md", "to": "c12/b.md"})
        finally:
            server.stop()
        item_id = receipt["item_id"]
        before = observe(item_id)
        snapshot = root / "tenant-a" / "state.json"
        log = root / "tenant-a" / "log.jsonl"
        log_bytes = log.read_bytes()
        snapshot.unlink()
        lost = observe(item_id)
        state = json.loads(snapshot.read_text())
        state["format"] = 1
        state.pop("history", None)
        snapshot.write_text(json.dumps(state))
        older = observe(item_id)
        ok = lost == before and older == before and log.read_bytes() == log_bytes
        changes = [entry["change"] for entry in before[0]]
        return ok, f"history {changes} survives a lost and a format-1 snapshot; log bytes unchanged"

    criterion("C12", c12)


def tenant_criterion(root: pathlib.Path) -> None:
    """C13: another tenant's item id is not found; a read grant cannot move or delete."""

    def c13() -> tuple[bool, str]:
        server = Daemon(root)
        try:
            owner = Mcp(server.address, token="token-a")
            other = Mcp(server.address, token="token-b")
            reader = Mcp(server.address, token="token-a-read")
            text = write(owner, "c13/a.md", "tenant a")
            media = register(server, owner, "c13/m.bin", b"tenant a bytes")
            foreign = [
                other.call("text_read", {"item_id": text["item_id"]})["outcome"],
                other.call("media_stat", {"item_id": media["item_id"]})["outcome"],
                other.call("item_history", {"item_id": text["item_id"]})["outcome"],
            ]
            grants = [
                refusal(reader, "item_move", {"from": "c13/a.md", "to": "c13/b.md"}),
                refusal(reader, "item_delete", {"path": "c13/a.md"}),
            ]
            history = reader.call("item_history", {"item_id": text["item_id"]})["outcome"]
        finally:
            server.stop()
        ok = foreign == ["not_found"] * 3 and grants == ["no_grant"] * 2 and history == "served"
        return ok, f"foreign {foreign}; read-only move/delete {grants}; history {history}"

    criterion("C13", c13)


def main() -> int:
    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        server = Daemon(root)
        try:
            item_criteria(server, root)
        finally:
            server.stop()
    with tempfile.TemporaryDirectory() as directory:
        fold_criterion(pathlib.Path(directory))
    with tempfile.TemporaryDirectory() as directory:
        tenant_criterion(pathlib.Path(directory))

    earlier = []
    for script in ("acceptance_first_slice.py", "acceptance_second_slice.py"):
        run = subprocess.run(
            [sys.executable, str(REPO / "scripts" / script)],
            capture_output=True,
            text=True,
            check=False,
        )
        earlier.append((script, run.returncode))
    check("C16", all(code == 0 for _, code in earlier), f"earlier acceptance scripts: {earlier}")

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(FAILURES)}")
        return 1
    print("all third-slice criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
