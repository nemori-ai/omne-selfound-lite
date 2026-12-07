#!/usr/bin/env python3
"""End-to-end acceptance for the first slice.

Starts the real daemon in a temporary directory and proves C1 through C13 of
the slice's spec over the real faces: the MCP streamable-HTTP endpoint and
the content endpoint. Each criterion prints one PASS/FAIL line with the
evidence that decided it. Exit code 0 only when every criterion passes.

Usage:
    python3 scripts/acceptance_first_slice.py
"""

from __future__ import annotations

import hashlib
import pathlib
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

FAILURES: list[str] = []


def check(name: str, condition: bool, detail: str) -> None:
    status = "PASS" if condition else "FAIL"
    print(f"{name:<4} {status}  {detail}")
    if not condition:
        FAILURES.append(name)


def digest_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def content_call(daemon, method, digest, *, token="token-a", body=None, range_header=None):
    import http.client

    host, port = daemon.address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    headers = {"Authorization": f"Bearer {token}"}
    if range_header:
        headers["Range"] = range_header
    connection.request(method, f"/content/{digest}", body=body, headers=headers)
    response = connection.getresponse()
    data = response.read()
    response_headers = {key.lower(): value for key, value in response.getheaders()}
    connection.close()
    return response.status, response_headers, data


def put_bytes(daemon, data, token="token-a"):
    return content_call(daemon, "PUT", digest_of(data), token=token, body=data)


def main() -> int:
    build_binary()
    with __import__("tempfile").TemporaryDirectory() as root:
        root = pathlib.Path(root)
        daemon = Daemon(root)
        try:
            client = Mcp(daemon.address)
            run(client, daemon, root)
        finally:
            daemon.stop()

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(FAILURES)}")
        return 1
    print("all 13 criteria hold")
    return 0


def run(client: Mcp, daemon, root: pathlib.Path) -> None:
    # C1: an empty declaration accepts text and media; reads agree.
    text = client.call("text_write", {"path": "notes/a.md", "body": "hello"})
    read = client.call("text_read", {"path": "notes/a.md"})
    data = b"binary bytes"
    put_status, _, _ = put_bytes(daemon, data)
    media = client.call(
        "media_write",
        {
            "path": "media/a.bin",
            "media_type": "application/octet-stream",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    stat = client.call("media_stat", {"path": "media/a.bin"})
    check(
        "C1",
        text["outcome"] == "applied"
        and read["item"]["body"] == "hello"
        and put_status == 201
        and media["outcome"] == "applied"
        and stat["item"]["digest"] == digest_of(data),
        f"text version {read['item']['version']}, media size {stat['item']['size']}",
    )

    # C2: one path space; a cross-kind write is path_occupied.
    crossed = client.call("text_write", {"path": "media/a.bin", "body": "x"})
    check(
        "C2",
        crossed["outcome"] == "rejected" and crossed["violations"][0]["code"] == "path_occupied",
        "text on a media path is path_occupied",
    )

    # C3: blind overwrite, stale-base conflict, append keeps the old body.
    overwritten = client.call("text_write", {"path": "notes/a.md", "body": "two"})
    stale = client.call("text_write", {"path": "notes/a.md", "body": "x", "based_on": 1})
    appended = client.call("text_append", {"path": "notes/a.md", "addition": "!"})
    body = client.call("text_read", {"path": "notes/a.md"})["item"]["body"]
    check(
        "C3",
        overwritten["receipt"]["version"] == 2
        and stale["violations"][0]["code"] == "version_conflict"
        and appended["receipt"]["version"] == 3
        and body == "two!",
        f"versions 2 then 3; body {body!r}",
    )

    # C4: a receipt position reads your own write; a future one is not_caught_up.
    receipt = appended["receipt"]
    caught = client.call("text_read", {"path": "notes/a.md", "at_least": receipt["position"]})
    future = client.call("text_read", {"path": "notes/a.md", "at_least": 99})
    check(
        "C4",
        caught["outcome"] == "served" and future["outcome"] == "not_caught_up",
        f"watermark {future.get('watermark')} < requested {future.get('requested')}",
    )

    # C5: bounded listing with total, partial and next.
    for name in ["b", "c", "d"]:
        client.call("text_write", {"path": f"notes/{name}.md", "body": name})
    first_page = client.call("item_list", {"prefix": "notes/", "limit": 2})
    second_page = client.call(
        "item_list", {"prefix": "notes/", "limit": 2, "cursor": first_page["next"]}
    )
    check(
        "C5",
        first_page["total"] == 4
        and first_page["partial"] is True
        and len(first_page["items"]) == 2
        and second_page["partial"] is False
        and [item["path"] for item in second_page["items"]] == ["notes/c.md", "notes/d.md"],
        f"total {first_page['total']}, next {first_page['next']}",
    )

    # C7: replay by operation id; a different request under the same id conflicts.
    first = client.call(
        "text_write", {"path": "notes/op.md", "body": "op", "operation_id": "accept-op"}
    )
    replay = client.call(
        "text_write", {"path": "notes/op.md", "body": "op", "operation_id": "accept-op"}
    )
    conflict = client.call(
        "text_write", {"path": "notes/op.md", "body": "other", "operation_id": "accept-op"}
    )
    check(
        "C7",
        first["outcome"] == "applied"
        and replay["outcome"] == "replayed"
        and replay["receipt"]["position"] == first["receipt"]["position"]
        and conflict["outcome"] == "conflict",
        "same request replayed the original receipt; another request conflicted",
    )

    # C8: content is addressed by digest and written once.
    repeated = put_bytes(daemon, data)[0]
    missing = client.call(
        "media_write",
        {
            "path": "media/missing.bin",
            "media_type": "text/plain",
            "size": 3,
            "digest": digest_of(b"abc"),
        },
    )
    mismatch_status, _, _ = content_call(daemon, "PUT", digest_of(b"other"), body=data)
    check(
        "C8",
        repeated == 200
        and missing["violations"][0]["code"] == "content_missing"
        and mismatch_status == 400,
        "duplicate PUT 200; missing content_missing; mismatched bytes 400",
    )

    # C9: a range read returns exactly those bytes and a Content-Range.
    resolved = client.call("media_read", {"path": "media/a.bin", "start": 2, "end": 5})
    status, headers, ranged = content_call(daemon, "GET", digest_of(data), range_header="bytes=2-5")
    invalid_status, _, _ = content_call(daemon, "GET", digest_of(data), range_header="bytes=0-999")
    missing_status, _, _ = content_call(daemon, "GET", digest_of(b"absent"))
    check(
        "C9",
        resolved["outcome"] == "served"
        and status == 206
        and ranged == data[2:6]
        and headers.get("content-range") == f"bytes 2-5/{len(data)}"
        and invalid_status == 416
        and missing_status == 404,
        f"bytes {ranged!r}, Content-Range {headers.get('content-range')}",
    )

    # C10: tenants cannot see or write each other's items or content.
    other = Mcp(daemon.address, token="token-b")
    other.call("text_write", {"path": "notes/a.md", "body": "tenant-b"})
    other_read = other.call("text_read", {"path": "notes/a.md"})["item"]["body"]
    mine = client.call("text_read", {"path": "notes/a.md"})["item"]["body"]
    foreign_status, _, _ = content_call(daemon, "GET", digest_of(data), token="token-b")
    check(
        "C10",
        other_read == "tenant-b" and mine == "two!" and foreign_status == 404,
        "separate bodies and separate content stores",
    )

    # C11: every observed outcome is a member of its closed set.
    observed = {
        client.call("text_read", {"path": "notes/none.md"})["outcome"],
        client.call("item_list", {"prefix": "notes/"})["outcome"],
        client.call("media_stat", {"path": "notes/a.md"})["outcome"],
    }
    check(
        "C11",
        observed <= {"served", "not_found", "not_caught_up", "wrong_kind", "rejected"},
        f"observed {sorted(observed)}",
    )

    # C12: over-limit requests are named, never truncated.
    limit_error = client.call_raw("item_list", {"limit": 201})
    range_error = client.call_raw("media_read", {"path": "media/a.bin", "start": 0, "end": 999})
    body_error = client.call("text_write", {"path": "notes/huge.md", "body": "x" * 2_000_000})
    check(
        "C12",
        limit_error[0]
        and limit_error[1]["code"] == "limit_too_large"
        and range_error[0]
        and range_error[1]["code"] == "range_invalid"
        and body_error["violations"][0]["code"] == "body_too_large",
        "limit_too_large, range_invalid, body_too_large",
    )

    # C13: eight tools; the content endpoint shares the MCP token and tenant.
    names = [tool["name"] for tool in client.tools()]
    anonymous = content_call(daemon, "GET", digest_of(data), token="not-a-token")[0]
    check(
        "C13",
        names
        == [
            "text_write",
            "text_append",
            "text_read",
            "item_list",
            "media_write",
            "media_stat",
            "media_read",
            "search",
        ]
        and anonymous == 401,
        "eight tools; an unknown token is refused on the content endpoint too",
    )

    # C6 last: it restarts the daemon, so everything above must already hold.
    daemon.stop()
    log = root / "tenant-a" / "log.jsonl"
    with log.open("ab") as handle:
        handle.write(b'{"position":999,"operation_id":null')

    restarted = Daemon(root)
    try:
        client = Mcp(restarted.address)
        survived = client.call("text_read", {"path": "notes/a.md"})["item"]["body"]
        resumed = client.call("text_write", {"path": "notes/after.md", "body": "recovered"})
        check(
            "C6",
            survived == "two!" and resumed["outcome"] == "applied",
            (
                f"torn tail truncated; read back {survived!r}; "
                f"write resumed at {resumed['receipt']['position']}"
            ),
        )
    finally:
        restarted.stop()


if __name__ == "__main__":
    raise SystemExit(main())
