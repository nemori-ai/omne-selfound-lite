"""End-to-end tests for uploads in parts.

Property guarded (S-8): bytes sent in parts cannot be read, and cannot be
referred to, before the whole of them has been checked against the digest;
an upload that is given up, runs out or fails that check leaves nothing
readable. Every test drives the real daemon over HTTP on real files.

The parts are small here (`ENGRAM_PART_BYTES`), so an object of a few
kilobytes takes several. The acceptance script sends 100 MiB in parts of
the default size.
"""

from __future__ import annotations

import pathlib
import time

import pytest
import uploads
from support import Daemon, Mcp, build_binary

PART = 1024
# Eight full parts and a short one.
DATA = bytes(index % 251 for index in range(PART * 8 + 300))
DIGEST = uploads.digest_of(DATA)
SMALL = {"ENGRAM_PART_BYTES": str(PART)}


@pytest.fixture()
def daemon(tmp_path):
    build_binary()
    server = Daemon(tmp_path, SMALL)
    yield server
    server.stop()


def register(client: Mcp, path: str, digest: str, size: int) -> dict:
    return client.call(
        "media_write",
        {"path": path, "media_type": "application/octet-stream", "size": size, "digest": digest},
    )


def upload_dirs(root: pathlib.Path) -> list[str]:
    directory = root / "tenant-a" / "content" / "uploads"
    return sorted(entry.name for entry in directory.iterdir()) if directory.exists() else []


def upload_parts(root: pathlib.Path) -> list[str]:
    """The part files kept under the upload area's slots."""
    directory = root / "tenant-a" / "content" / "uploads"
    if not directory.exists():
        return []
    return sorted(
        str(part.relative_to(directory))
        for slot in directory.iterdir()
        for part in slot.iterdir()
        if part.name.startswith("part-")
    )


def test_bytes_sent_in_parts_are_stored_and_read_back(daemon):
    """C12: an object sent in parts is registered and read back by range.

    Until it is completed its digest has no bytes: a read is `content_missing`
    and `media_write` is rejected. Afterwards it is an ordinary media item.
    Serving parts before the whole was checked turns this red.
    """
    client = Mcp(daemon.address)
    status, begun = uploads.begin(daemon.address, DIGEST, len(DATA))
    assert status == 200
    assert begun == {
        "outcome": "in_progress",
        "upload_id": begun["upload_id"],
        "part_bytes": PART,
        "parts": 9,
        "received": [],
    }
    for part in range(9):
        status, body = uploads.read_range(daemon.address, DIGEST, 0, 0)
        assert (status, uploads.error_of(body)["code"]) == (404, "content_missing")
        early = register(client, "media/early.bin", DIGEST, len(DATA))
        assert early["outcome"] == "rejected", early
        assert early["violations"][0]["code"] == "content_missing"
        status, body = uploads.put_part(
            daemon.address, begun["upload_id"], part, uploads.part_of(DATA, PART, part)
        )
        assert status == 204, body
    status, body = uploads.read_range(daemon.address, DIGEST, 0, 0)
    assert status == 404, "every part is there, and still nothing is stored"

    status, body = uploads.complete(daemon.address, begun["upload_id"])
    assert status == 204, body
    registered = register(client, "media/whole.bin", DIGEST, len(DATA))
    assert registered["outcome"] == "applied", registered
    # Ranges inside a part, across two parts, and the short last part.
    for start, end in [
        (0, 0),
        (10, 500),
        (PART - 1, PART),
        (3000, 5200),
        (PART * 8, len(DATA) - 1),
    ]:
        status, body = uploads.read_range(daemon.address, DIGEST, start, end)
        assert status == 206
        assert body == DATA[start : end + 1], (start, end)
    stat = client.call("media_stat", {"path": "media/whole.bin"})
    assert (stat["item"]["digest"], stat["item"]["size"]) == (DIGEST, len(DATA))
    assert upload_parts(daemon.data_root) == [], "a completed upload leaves no parts behind"
    for name in upload_dirs(daemon.data_root):
        assert DIGEST.removeprefix("sha256:") not in name, "a slot is not named by the digest"

    # Complete, and so is asking again.
    assert uploads.begin(daemon.address, DIGEST, len(DATA))[1] == {"outcome": "exists"}
    assert uploads.complete(daemon.address, begun["upload_id"])[0] == 204
    status, body = uploads.put_part(daemon.address, begun["upload_id"], 0, DATA[:PART])
    assert status == 409, body


def test_an_interrupted_upload_goes_on_from_the_parts_received(tmp_path):
    """C12: a sender that lost its connection, and a daemon that was restarted.

    Beginning again for the same digest and size answers with the same
    upload and the parts it has, on the same daemon and on the next one over
    the same data root, so only the rest is sent. Losing the parts on a
    restart, or starting a second upload, turns this red.
    """
    build_binary()
    first = Daemon(tmp_path, SMALL)
    try:
        left = uploads.send(first.address, DATA, stop_after=4)
        assert (left["sent"], left["completed"]) == ([0, 1, 2, 3], False)
        again = uploads.send(first.address, DATA, stop_after=2)
        assert again["upload_id"] == left["upload_id"]
        assert (again["found"], again["sent"]) == ([0, 1, 2, 3], [4, 5])
    finally:
        first.stop()

    second = Daemon(tmp_path, SMALL)
    try:
        status, body = uploads.read_range(second.address, DIGEST, 0, 0)
        assert status == 404, "nothing is stored across the restart either"
        rest = uploads.send(second.address, DATA)
        assert rest["upload_id"] == left["upload_id"]
        assert (rest["found"], rest["sent"], rest["completed"]) == (
            [0, 1, 2, 3, 4, 5],
            [6, 7, 8],
            True,
        )
        status, body = uploads.read_range(second.address, DIGEST, 0, len(DATA) - 1)
        assert (status, body) == (206, DATA)
    finally:
        second.stop()


def test_completing_with_parts_missing_is_refused_and_names_them(daemon):
    """C12: an early completion is `upload_incomplete`, and the upload goes on."""
    left = uploads.send(daemon.address, DATA, stop_after=3)
    status, body = uploads.complete(daemon.address, left["upload_id"])
    error = uploads.error_of(body)
    assert (status, error["code"]) == (409, "upload_incomplete")
    assert error["details"] == {"missing": "3,4,5,6,7,8", "missing_count": "6"}
    assert uploads.read_range(daemon.address, DIGEST, 0, 0)[0] == 404
    assert uploads.send(daemon.address, DATA)["found"] == [0, 1, 2]


def test_parts_that_do_not_hash_to_the_digest_leave_nothing(daemon):
    """C12, S-8: the whole is checked when it is completed.

    Every part arrives and is the right length, one has other bytes than the
    digest was taken over. Completing is `content_corrupt`; nothing can be
    read or registered under the digest, the upload is gone, and no part is
    left on disk. Completing without checking the digest turns this red.
    """
    client = Mcp(daemon.address)
    status, begun = uploads.begin(daemon.address, DIGEST, len(DATA))
    wrong = bytearray(DATA)
    wrong[PART * 5 + 7] ^= 0xFF
    for part in range(begun["parts"]):
        status, body = uploads.put_part(
            daemon.address, begun["upload_id"], part, uploads.part_of(bytes(wrong), PART, part)
        )
        assert status == 204, body

    status, body = uploads.complete(daemon.address, begun["upload_id"])
    assert (status, uploads.error_of(body)["code"]) == (400, "content_corrupt")
    status, body = uploads.read_range(daemon.address, DIGEST, 0, 0)
    assert (status, uploads.error_of(body)["code"]) == (404, "content_missing")
    assert uploads.read_range(daemon.address, uploads.digest_of(bytes(wrong)), 0, 0)[0] == 404
    refused = register(client, "media/wrong.bin", DIGEST, len(DATA))
    assert refused["violations"][0]["code"] == "content_missing"
    status, body = uploads.complete(daemon.address, begun["upload_id"])
    assert (status, uploads.error_of(body)["code"]) == (404, "upload_not_found")
    assert upload_dirs(daemon.data_root) == []
    content = daemon.data_root / "tenant-a" / "content" / "sha256"
    assert not content.exists() or list(content.iterdir()) == []

    # The sender begins again from nothing and this time sends the bytes.
    assert uploads.send(daemon.address, DATA)["found"] == []
    assert uploads.read_range(daemon.address, DIGEST, 0, len(DATA) - 1) == (206, DATA)


def test_an_upload_given_up_leaves_nothing(daemon):
    """C12: giving an upload up drops its parts; doing it again changes nothing."""
    left = uploads.send(daemon.address, DATA, stop_after=5)
    slots = upload_dirs(daemon.data_root)
    assert len(slots) == 1, slots
    assert slots[0] != left["upload_id"]
    assert DIGEST.removeprefix("sha256:") not in slots[0]
    assert uploads.abort(daemon.address, left["upload_id"])[0] == 204
    assert upload_dirs(daemon.data_root) == []
    assert uploads.abort(daemon.address, left["upload_id"])[0] == 204
    status, body = uploads.put_part(daemon.address, left["upload_id"], 5, DATA[:PART])
    assert (status, uploads.error_of(body)["code"]) == (404, "upload_not_found")
    assert uploads.send(daemon.address, DATA, stop_after=1)["found"] == []


def test_an_upload_nobody_touches_is_dropped(tmp_path):
    """C12: an upload left alone for longer than it is kept runs out by itself."""
    build_binary()
    server = Daemon(tmp_path, {**SMALL, "ENGRAM_UPLOAD_SECONDS": "1"})
    try:
        left = uploads.send(server.address, DATA, stop_after=2)
        assert len(upload_dirs(tmp_path)) == 1
        deadline = time.monotonic() + 15
        while upload_dirs(tmp_path) and time.monotonic() < deadline:
            time.sleep(0.2)
        assert upload_dirs(tmp_path) == [], "the upload was still there after 15 s"
        status, body = uploads.put_part(server.address, left["upload_id"], 2, DATA[:PART])
        assert (status, uploads.error_of(body)["code"]) == (404, "upload_not_found")
    finally:
        server.stop()


def test_what_is_over_a_limit_is_refused_by_name(tmp_path):
    """C12: the total bound stops an upload when it is begun; one PUT has its own.

    An object over the total is `media_too_large` at the start, and nothing
    is begun. One over what a whole PUT carries is refused there, pointed at
    the parts, and goes through in parts. Finding the bound out only after
    the bytes were sent turns this red.
    """
    build_binary()
    limits = {**SMALL, "ENGRAM_MEDIA_BYTES": "5000", "ENGRAM_MEDIA_PUT_BYTES": "2000"}
    server = Daemon(tmp_path, limits)
    try:
        client = Mcp(server.address)
        described = client.call("describe", {})["limits"]
        assert described["media_bytes"] == 5000
        assert described["media_put_bytes"] == 2000
        assert described["part_bytes"] == PART
        assert described["upload_seconds"] == 24 * 60 * 60

        status, refused = uploads.begin(server.address, DIGEST, 5001)
        assert (status, refused["error"]["code"]) == (413, "media_too_large")
        assert "5000" in refused["error"]["message"]
        assert upload_dirs(tmp_path) == []

        fits = DATA[:5000]
        status, body = uploads.call(
            server.address, "PUT", f"/content/{uploads.digest_of(fits)}", body=fits
        )
        error = uploads.error_of(body)
        assert (status, error["code"]) == (413, "media_too_large")
        assert "/content/uploads" in error["message"], "the refusal says where to go"
        # Asked before sending, both refusals come without a byte of body.
        status, body = uploads.offer(
            server.address, "PUT", f"/content/{uploads.digest_of(fits)}", len(fits)
        )
        assert (status, uploads.error_of(body)["code"]) == (413, "media_too_large")
        assert uploads.offer(server.address, "PUT", f"/content/{DIGEST}", 2000)[0] == 100
        sent = uploads.send(server.address, fits, stop_after=1)
        status, body = uploads.offer(
            server.address, "PUT", f"/content/uploads/{sent['upload_id']}/parts/1", PART + 1
        )
        assert (status, uploads.error_of(body)["code"]) == (413, "invalid_request")
        sent = uploads.send(server.address, fits)
        assert (sent["parts"], sent["completed"]) == (5, True)
        assert register(client, "media/fits.bin", sent["digest"], 5000)["outcome"] == "applied"
    finally:
        server.stop()


def test_a_part_is_taken_only_as_declared(daemon):
    """C12: a part is its number's bytes, of its number's length, once."""
    _, begun = uploads.begin(daemon.address, DIGEST, len(DATA))
    upload_id = begun["upload_id"]

    def refused(part: object, data: bytes) -> tuple[int, str]:
        status, body = uploads.put_part(daemon.address, upload_id, part, data)  # type: ignore[arg-type]
        return status, uploads.error_of(body)["code"]

    assert uploads.put_part(daemon.address, upload_id, 0, DATA[:PART])[0] == 204
    assert uploads.put_part(daemon.address, upload_id, 0, DATA[:PART])[0] == 204, "the same again"
    assert refused(0, b"x" * PART) == (400, "invalid_request")
    assert refused(1, DATA[:100]) == (400, "invalid_request")
    assert refused(8, DATA[:PART]) == (400, "invalid_request")
    assert refused(9, DATA[:300]) == (400, "invalid_request")
    assert refused("two", DATA[:PART]) == (400, "invalid_request")
    assert refused(1, DATA[: PART + 1]) == (413, "invalid_request")
    assert uploads.send(daemon.address, DATA, stop_after=0)["found"] == [0]


def test_uploads_keep_the_endpoints_grants_and_tenancy(daemon):
    """C12: an upload is its tenant's, and sending needs the write grant."""
    status, begun = uploads.begin(daemon.address, DIGEST, len(DATA))
    upload_id = begun["upload_id"]
    part = DATA[:PART]
    for token in (None, "token-a-read", "no-such-token"):
        assert uploads.begin(daemon.address, DIGEST, len(DATA), token=token)[0] == 401
        assert uploads.put_part(daemon.address, upload_id, 0, part, token=token)[0] == 401
        assert uploads.complete(daemon.address, upload_id, token=token)[0] == 401
        assert uploads.abort(daemon.address, upload_id, token=token)[0] == 401
    # Another tenant's token names no such upload, and giving it up there
    # does not touch this tenant's.
    status, body = uploads.put_part(daemon.address, upload_id, 0, part, token="token-b")
    assert (status, uploads.error_of(body)["code"]) == (404, "upload_not_found")
    assert uploads.abort(daemon.address, upload_id, token="token-b")[0] == 204
    assert uploads.put_part(daemon.address, upload_id, 0, part)[0] == 204
    assert uploads.send(daemon.address, DATA)["found"] == [0]
    assert uploads.read_range(daemon.address, DIGEST, 0, 0, token="token-b")[0] == 404

    status, body = uploads.call(daemon.address, "POST", "/content/uploads", body=b"{not json")
    assert (status, uploads.error_of(body)["code"]) == (400, "invalid_request")
    status, refused = uploads.begin(daemon.address, "md5:abc", 3)
    assert (status, refused["error"]["code"]) == (400, "invalid_request")
