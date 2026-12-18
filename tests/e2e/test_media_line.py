"""End-to-end tests for the media line.

Bytes travel over the content endpoint with the same bearer token as the
MCP face; metadata travels over MCP. Each test pins the promise it proves.
"""

from __future__ import annotations

import hashlib
import sqlite3

import pytest
from support import COMPOSITION, TOOLS, Daemon, Mcp, build_binary


def digest_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def content_call(
    daemon,
    method: str,
    digest: str,
    *,
    token: str = "token-a",
    body: bytes | None = None,
    range_header: str | None = None,
):
    import http.client

    host, port = daemon.address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    headers = {"Authorization": f"Bearer {token}"}
    if range_header:
        headers["Range"] = range_header
    connection.request(method, f"/content/{digest}", body=body, headers=headers)
    response = connection.getresponse()
    data = response.read()
    headers = {key.lower(): value for key, value in response.getheaders()}
    connection.close()
    return response.status, headers, data


def put_bytes(daemon, data: bytes, token: str = "token-a"):
    return content_call(daemon, "PUT", digest_of(data), token=token, body=data)


@pytest.fixture()
def daemon(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


def test_tools_list_exposes_the_contract_tools(client):
    names = [tool["name"] for tool in client.tools()]
    assert names == TOOLS


def test_upload_register_stat_and_range_read(daemon, client):
    data = b"0123456789"
    digest = digest_of(data)
    status, _, _ = put_bytes(daemon, data)
    assert status == 201

    registered = client.call(
        "media_write",
        {
            "path": "media/ten.bin",
            "media_type": "application/octet-stream",
            "size": len(data),
            "digest": digest,
        },
    )
    assert registered["outcome"] == "applied"

    stat = client.call("media_stat", {"path": "media/ten.bin"})
    assert stat["outcome"] == "served"
    assert stat["item"]["digest"] == digest
    assert stat["item"]["size"] == len(data)

    resolved = client.call("media_read", {"path": "media/ten.bin", "start": 2, "end": 5})
    assert resolved["outcome"] == "served"
    assert (resolved["start"], resolved["end"], resolved["size"]) == (2, 5, 10)

    status, headers, body = content_call(daemon, "GET", digest, range_header="bytes=2-5")
    assert status == 206
    assert body == data[2:6]
    assert headers["content-range"] == "bytes 2-5/10"


def test_put_is_idempotent_and_a_mismatched_body_is_refused(daemon):
    data = b"abc"
    assert put_bytes(daemon, data)[0] == 201
    assert put_bytes(daemon, data)[0] == 200

    # The URL names a digest the body does not hash to.
    status, _, body = content_call(daemon, "PUT", digest_of(b"other"), body=data)
    assert status == 400
    assert b"content_corrupt" in body


def test_media_write_without_bytes_is_content_missing_then_succeeds(daemon, client):
    data = b"payload"
    digest = digest_of(data)
    missing = client.call(
        "media_write",
        {"path": "media/a.bin", "media_type": "text/plain", "size": len(data), "digest": digest},
    )
    assert missing["outcome"] == "rejected"
    assert missing["violations"][0]["code"] == "content_missing"

    put_bytes(daemon, data)
    applied = client.call(
        "media_write",
        {"path": "media/a.bin", "media_type": "text/plain", "size": len(data), "digest": digest},
    )
    assert applied["outcome"] == "applied"


def test_range_bounds_are_named_not_clamped(daemon, client):
    data = b"0123456789"
    put_bytes(daemon, data)
    client.call(
        "media_write",
        {
            "path": "media/a.bin",
            "media_type": "text/plain",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    is_error, payload = client.call_raw(
        "media_read", {"path": "media/a.bin", "start": 5, "end": 99}
    )
    assert is_error
    assert payload["code"] == "range_invalid"
    is_error, payload = client.call_raw("media_read", {"path": "media/a.bin", "start": 4, "end": 2})
    assert is_error
    assert payload["code"] == "range_invalid"


def test_range_wider_than_the_limit_is_named(tmp_path):
    build_binary()
    server = Daemon(tmp_path, {"ENGRAM_RANGE_BYTES": "4"})
    try:
        client = Mcp(server.address)
        data = b"0123456789"
        put_bytes(server, data)
        client.call(
            "media_write",
            {
                "path": "media/a.bin",
                "media_type": "text/plain",
                "size": len(data),
                "digest": digest_of(data),
            },
        )
        is_error, payload = client.call_raw(
            "media_read", {"path": "media/a.bin", "start": 0, "end": 9}
        )
        assert is_error
        assert payload["code"] == "range_too_large"
    finally:
        server.stop()


def test_get_of_a_missing_digest_is_content_missing(daemon):
    status, _, body = content_call(daemon, "GET", digest_of(b"nothing"))
    assert status == 404
    assert b"content_missing" in body


def test_content_is_tenant_scoped(daemon):
    data = b"secret"
    put_bytes(daemon, data, token="token-a")
    status, _, body = content_call(daemon, "GET", digest_of(data), token="token-b")
    assert status == 404
    assert b"content_missing" in body


def test_paths_are_shared_and_cross_kind_is_refused(daemon, client):
    client.call("text_write", {"path": "shared/x", "body": "text"})
    data = b"bytes"
    put_bytes(daemon, data)
    refused = client.call(
        "media_write",
        {
            "path": "shared/x",
            "media_type": "text/plain",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    assert refused["outcome"] == "rejected"
    assert refused["violations"][0]["code"] == "path_occupied"

    applied = client.call(
        "media_write",
        {
            "path": "media/y",
            "media_type": "text/plain",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    assert applied["outcome"] == "applied"
    crossed = client.call("text_write", {"path": "media/y", "body": "text"})
    assert crossed["outcome"] == "rejected"
    assert crossed["violations"][0]["code"] == "path_occupied"


def test_mixed_listing_filters_by_kind(daemon, client):
    client.call("text_write", {"path": "both/t.md", "body": "text"})
    data = b"m"
    put_bytes(daemon, data)
    client.call(
        "media_write",
        {
            "path": "both/m.bin",
            "media_type": "text/plain",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    everything = client.call("item_list", {"prefix": "both/"})
    assert everything["total"] == 2
    only_media = client.call("item_list", {"prefix": "both/", "kind": "media"})
    assert [item["path"] for item in only_media["items"]] == ["both/m.bin"]
    only_text = client.call("item_list", {"prefix": "both/", "kind": "text"})
    assert [item["path"] for item in only_text["items"]] == ["both/t.md"]


def test_upload_larger_than_the_limit_is_named(tmp_path):
    build_binary()
    server = Daemon(tmp_path, {"ENGRAM_MEDIA_BYTES": "4"})
    try:
        status, _, body = put_bytes(server, b"12345")
        assert status == 413
        assert b"media_too_large" in body
    finally:
        server.stop()


def test_media_restart_serves_the_same_metadata_and_bytes(tmp_path):
    build_binary()
    data = b"persisted bytes"
    first = Daemon(tmp_path)
    try:
        client = Mcp(first.address)
        put_bytes(first, data)
        client.call(
            "media_write",
            {
                "path": "media/p.bin",
                "media_type": "text/plain",
                "size": len(data),
                "digest": digest_of(data),
            },
        )
    finally:
        first.stop()

    second = Daemon(tmp_path)
    try:
        client = Mcp(second.address)
        stat = client.call("media_stat", {"path": "media/p.bin"})
        assert stat["item"]["size"] == len(data)
        status, _, body = content_call(second, "GET", digest_of(data))
        assert status == 200
        assert body == data
    finally:
        second.stop()


def log_bytes_of(data_root):
    """What the composition keeps of the tenant's log, as bytes."""
    if COMPOSITION == "file":
        return (data_root / "tenant-a" / "log.jsonl").read_bytes()
    database = sqlite3.connect(f"file:{data_root / 'engram.db'}?mode=ro", uri=True, timeout=5)
    try:
        rows = database.execute(
            "SELECT bytes FROM log WHERE tenant = ? ORDER BY position", ("tenant-a",)
        ).fetchall()
    finally:
        database.close()
    return b"".join(bytes(row[0]) for row in rows)


def test_one_run_serves_two_domains_and_no_clear_bytes_are_on_disk(daemon, client):
    """C5 content half and C6: bytes uploaded once are cited by two items in
    two domains, kept in one run of the content directory, and neither the
    bytes nor the digest's hex is in the log, the content directory or the
    completed upload area."""
    data = b"a distinctive stretch of uploaded bytes 7731 " * 3
    title = "distinctive-title-8842"
    digest = digest_of(data)
    hexed = digest.removeprefix("sha256:").encode()
    assert put_bytes(daemon, data)[0] == 201
    assert client.call("domain_create", {"name": "research"})["outcome"] == "applied"
    for domain in (None, "research"):
        arguments = {
            "path": "media/shared.bin",
            "media_type": "application/octet-stream",
            "size": len(data),
            "digest": digest,
            "title": title,
        }
        if domain is not None:
            arguments["domain"] = domain
        assert client.call("media_write", arguments)["outcome"] == "applied"

    content_root = daemon.data_root / "tenant-a" / "content"
    blobs = [path for path in (content_root / "blobs").iterdir() if path.is_file()]
    assert len(blobs) == 1, blobs
    for path in [path for path in content_root.rglob("*") if path.is_file()]:
        raw = path.read_bytes()
        assert data not in raw, path
        assert data[:16] not in raw, path
        assert hexed not in raw, path
        assert hexed not in path.name.encode(), path
    held = log_bytes_of(daemon.data_root)
    for needle in (data, hexed, title.encode()):
        assert needle not in held, needle

    status, _, body = content_call(daemon, "GET", digest, range_header="bytes=3-20")
    assert (status, body) == (206, data[3:21])
    status, _, body = content_call(daemon, "GET", digest)
    assert (status, body) == (200, data)


def test_a_changed_byte_in_a_chunk_answers_content_corrupt_only_for_that_chunk(daemon, client):
    """C6: one byte changed in a stored run fails the chunk it lies in by
    name; another chunk still reads."""
    size = 65536 + 200
    data = bytes((index * 29 + 7) % 251 for index in range(size))
    digest = digest_of(data)
    assert put_bytes(daemon, data)[0] == 201
    registered = client.call(
        "media_write",
        {
            "path": "media/tampered.bin",
            "media_type": "application/octet-stream",
            "size": size,
            "digest": digest,
        },
    )
    assert registered["outcome"] == "applied", registered

    blobs = [
        path
        for path in (daemon.data_root / "tenant-a" / "content" / "blobs").iterdir()
        if path.is_file()
    ]
    assert len(blobs) == 1
    stored = bytearray(blobs[0].read_bytes())
    stored[11 + 5] ^= 1
    blobs[0].write_bytes(bytes(stored))

    status, _, body = content_call(daemon, "GET", digest, range_header="bytes=0-10")
    assert status == 409, (status, body)
    assert b"content_corrupt" in body
    status, _, body = content_call(daemon, "GET", digest, range_header="bytes=65536-65600")
    assert (status, body) == (206, data[65536:65601])
