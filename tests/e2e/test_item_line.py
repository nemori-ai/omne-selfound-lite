"""End-to-end tests for the item line: versions, addresses, move and delete.

Every test drives the real daemon over HTTP. Each one names the promise it
proves; the address of a version is (item id, version), never (path, version).
"""

from __future__ import annotations

import hashlib
import json

import pytest
from support import Daemon, Mcp, build_binary, last_log_record, log_line, split_log_line
from test_media_line import content_call, digest_of, put_bytes


@pytest.fixture()
def daemon(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


def write(client, path: str, body: str) -> dict:
    result = client.call("text_write", {"path": path, "body": body})
    assert result["outcome"] == "applied", result
    return result["receipt"]


def register(daemon, client, path: str, data: bytes) -> dict:
    put_bytes(daemon, data)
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


def error_code(client, tool: str, arguments: dict) -> str:
    is_error, payload = client.call_raw(tool, arguments)
    assert is_error, f"{tool} was expected to be refused: {payload}"
    return payload["code"]


# --- versions and addresses -----------------------------------------------


def test_an_overwritten_body_reads_back_by_item_and_version(client):
    """C7: the old body comes back byte for byte, with where the item is now."""
    first = write(client, "notes/a.md", "the first body, héllo")
    second = write(client, "notes/a.md", "the second body")
    assert second["item_id"] == first["item_id"]
    assert (first["version"], second["version"]) == (1, 2)

    old = client.call("text_read", {"item_id": first["item_id"], "version": 1})
    assert old["outcome"] == "served"
    assert old["item"]["body"] == "the first body, héllo"
    assert old["item"]["version"] == 1
    assert old["item"]["path"] == "notes/a.md"
    assert old["latest_version"] == 2
    assert old["deleted"] is False

    # A range is taken from the old body, not from the current one.
    part = client.call(
        "text_read", {"item_id": first["item_id"], "version": 1, "start": 4, "end": 8}
    )
    assert part["item"]["body"] == "first"
    assert part["size"] == len("the first body, héllo".encode())

    # By item id without a version is the current item.
    current = client.call("text_read", {"item_id": first["item_id"]})
    assert current["item"]["body"] == "the second body"
    assert current["item"]["version"] == current["latest_version"] == 2

    # By path nothing changes: no latest_version, no deleted.
    by_path = client.call("text_read", {"path": "notes/a.md"})
    assert by_path["item"]["body"] == "the second body"
    assert "latest_version" not in by_path and "deleted" not in by_path


def test_history_lists_each_version_newest_first(client):
    """C5, current item: who, when, how and where for every version."""
    receipt = write(client, "notes/h.md", "one")
    client.call("text_append", {"path": "notes/h.md", "addition": " two"})
    write(client, "notes/h.md", "three")

    for address in ({"path": "notes/h.md"}, {"item_id": receipt["item_id"]}):
        history = client.call("item_history", address)
        assert history["outcome"] == "served"
        assert history["item_id"] == receipt["item_id"]
        assert history["kind"] == "text"
        assert history["latest_version"] == 3
        assert history["deleted"] is False
        assert (history["total"], history["partial"]) == (3, False)
        assert "next" not in history
        entries = history["entries"]
        assert [entry["version"] for entry in entries] == [3, 2, 1]
        assert [entry["change"] for entry in entries] == ["written", "written", "created"]
        assert [entry["intent"] for entry in entries] == [
            "tool:text_write",
            "tool:text_append",
            "tool:text_write",
        ]
        assert [entry["position"] for entry in entries] == [3, 2, 1]
        for entry in entries:
            assert entry["path"] == "notes/h.md"
            assert entry["initiated_by"] == "agent-a"
            assert entry["occurred_at"].startswith("unix:")


def test_history_is_bounded_and_pages_do_not_skip_or_repeat(client):
    """C6: a limit, an explicit partial, and a cursor that survives a write."""
    receipt = write(client, "notes/p.md", "v1")
    for number in range(2, 8):
        write(client, "notes/p.md", f"v{number}")
    item = {"item_id": receipt["item_id"]}

    assert error_code(client, "item_history", {**item, "limit": 201}) == "limit_too_large"
    assert client.call("item_history", {**item, "limit": 200})["total"] == 7
    assert error_code(client, "item_history", {**item, "limit": 0}) == "invalid_request"

    # A page that holds exactly what there is has nothing after it.
    exact = client.call("item_history", {**item, "limit": 7})
    assert (len(exact["entries"]), exact["partial"], "next" in exact) == (7, False, False)

    first = client.call("item_history", {**item, "limit": 3})
    assert [entry["version"] for entry in first["entries"]] == [7, 6, 5]
    assert (first["total"], first["partial"], first["next"]) == (7, True, 5)

    # A version written between two pages does not disturb the older pages.
    write(client, "notes/p.md", "v8")

    seen = [entry["version"] for entry in first["entries"]]
    cursor = first["next"]
    while True:
        page = client.call("item_history", {**item, "limit": 3, "cursor": cursor})
        seen += [entry["version"] for entry in page["entries"]]
        if not page["partial"]:
            assert "next" not in page
            break
        cursor = page["next"]
    assert seen == [7, 6, 5, 4, 3, 2, 1]

    # Default page: everything fits under 50.
    whole = client.call("item_history", item)
    assert (whole["total"], whole["partial"]) == (8, False)
    assert len(whole["entries"]) == 8


def test_addresses_answer_by_name(daemon, client):
    """C8, current items: every malformed or missing address has a name."""
    receipt = write(client, "notes/a.md", "body")
    media = register(daemon, client, "media/a.bin", b"0123456789")
    item_id = receipt["item_id"]

    beyond = client.call("text_read", {"item_id": item_id, "version": 9})
    assert beyond == {"outcome": "not_found", "item_id": item_id, "version": 9}
    unknown = client.call("text_read", {"item_id": "no-such-item"})
    assert unknown == {"outcome": "not_found", "item_id": "no-such-item"}
    assert client.call("item_history", {"item_id": "no-such-item"}) == {
        "outcome": "not_found",
        "item_id": "no-such-item",
    }
    assert client.call("item_history", {"path": "notes/none.md"}) == {
        "outcome": "not_found",
        "path": "notes/none.md",
    }

    for tool, extra in (
        ("text_read", {}),
        ("media_stat", {}),
        ("media_read", {"start": 0, "end": 1}),
        ("item_history", {}),
    ):
        both = {"path": "notes/a.md", "item_id": item_id, **extra}
        assert error_code(client, tool, both) == "invalid_request", tool
        assert error_code(client, tool, dict(extra)) == "invalid_request", tool
    for tool, extra in (
        ("text_read", {}),
        ("media_stat", {}),
        ("media_read", {"start": 0, "end": 1}),
    ):
        versioned_path = {"path": "notes/a.md", "version": 1, **extra}
        assert error_code(client, tool, versioned_path) == "invalid_request", tool

    # Kind is checked on the item, whatever version is named.
    wrong = client.call("text_read", {"item_id": media["item_id"], "version": 1})
    assert wrong == {"outcome": "wrong_kind", "actual": "media"}
    wrong = client.call("media_stat", {"item_id": item_id})
    assert wrong == {"outcome": "wrong_kind", "actual": "text"}


def test_a_hit_stays_citable_after_its_source_is_overwritten(client):
    """C9: the address a search returned still reads the cited passage."""
    write(client, "notes/cite.md", "the quick brown fox jumps over the lazy dog")
    found = client.call("search", {"query": "brown fox", "mode": "literal"})
    assert found["outcome"] == "served" and found["total"] == 1
    hit = found["hits"][0]
    snippet = hit["snippet"]["text"]

    write(client, "notes/cite.md", "nothing of the kind is left here")

    cited = client.call(
        "text_read",
        {
            "item_id": hit["item_id"],
            "version": hit["version"],
            "start": hit["range"]["start"],
            "end": hit["range"]["end"],
        },
    )
    assert cited["outcome"] == "served"
    assert snippet in cited["item"]["body"]
    assert cited["latest_version"] > hit["version"]


def test_media_versions_keep_their_digest_and_bytes(daemon, client):
    """C10: an old media version still names and yields its own bytes."""
    old_bytes, new_bytes = b"old bytes 0123", b"new bytes, longer than before"
    first = register(daemon, client, "media/m.bin", old_bytes)
    second = register(daemon, client, "media/m.bin", new_bytes)
    assert second["item_id"] == first["item_id"] and second["version"] == 2
    address = {"item_id": first["item_id"], "version": 1}

    stat = client.call("media_stat", address)
    assert stat["outcome"] == "served"
    assert stat["item"]["digest"] == digest_of(old_bytes)
    assert stat["item"]["size"] == len(old_bytes)
    assert stat["item"]["media_type"] == "application/octet-stream"
    assert (stat["latest_version"], stat["deleted"]) == (2, False)

    resolved = client.call("media_read", {**address, "start": 0, "end": len(old_bytes) - 1})
    assert resolved["outcome"] == "served"
    assert resolved["digest"] == digest_of(old_bytes)
    assert resolved["url"].endswith("/content/" + digest_of(old_bytes))
    status, _, body = content_call(daemon, "GET", resolved["digest"])
    assert status == 200
    assert "sha256:" + hashlib.sha256(body).hexdigest() == digest_of(old_bytes)

    # A range is judged against the old size.
    assert (
        error_code(client, "media_read", {**address, "start": 0, "end": len(new_bytes) - 1})
        == "range_invalid"
    )


def test_reads_by_address_honour_a_position_token(daemon, client):
    """Read-your-write holds for every read by address: a token equal to the
    receipt's position is served; one past the view is not_caught_up."""
    receipt = write(client, "notes/a.md", "one")
    write(client, "notes/a.md", "two")
    media = register(daemon, client, "media/a.bin", b"0123456789")
    reached = media["position"]
    ahead = reached + 1
    text = {"item_id": receipt["item_id"], "version": 1}
    for tool, arguments in (
        ("text_read", text),
        ("media_stat", {"item_id": media["item_id"]}),
        ("media_read", {"item_id": media["item_id"], "start": 0, "end": 3}),
        ("item_history", {"item_id": receipt["item_id"]}),
    ):
        served = client.call(tool, {**arguments, "at_least": reached})
        assert served["outcome"] == "served", tool
        assert served["position"] == reached, tool
        behind = client.call(tool, {**arguments, "at_least": ahead})
        assert behind == {"outcome": "not_caught_up", "watermark": reached, "requested": ahead}, (
            tool
        )


# --- the version list is a fold of the log ---------------------------------


def _observe(client, item_id: str) -> tuple:
    history = client.call("item_history", {"item_id": item_id})
    bodies = [
        client.call("text_read", {"item_id": item_id, "version": entry["version"]})["item"]["body"]
        for entry in history["entries"]
    ]
    return history["entries"], history["latest_version"], bodies


@pytest.mark.data_files
def test_the_version_list_survives_a_lost_or_outdated_snapshot(tmp_path):
    """C12: delete the snapshot, or hand the daemon an older format; nothing changes."""
    build_binary()
    server = Daemon(tmp_path)
    client = Mcp(server.address)
    receipt = write(client, "notes/a.md", "one")
    client.call("text_append", {"path": "notes/a.md", "addition": " two"})
    write(client, "notes/a.md", "three")
    before = _observe(client, receipt["item_id"])
    assert before[2] == ["three", "one two", "one"]
    server.stop()

    snapshot = tmp_path / "tenant-a" / "state.json"
    log = tmp_path / "tenant-a" / "log.jsonl"
    log_bytes = log.read_bytes()

    def restart_and_observe() -> tuple:
        server = Daemon(tmp_path)
        try:
            return _observe(Mcp(server.address), receipt["item_id"])
        finally:
            server.stop()

    snapshot.unlink()
    assert restart_and_observe() == before
    assert log.read_bytes() == log_bytes

    # An older program's checkpoint: the format number the program before
    # this one wrote, then format 1 without the entries this program's
    # checkpoint keeps.
    state = json.loads(snapshot.read_text())
    assert state["format"] == 5
    state["format"] = 4
    snapshot.write_text(json.dumps(state))
    assert restart_and_observe() == before

    state = json.loads(snapshot.read_text())
    state["format"] = 1
    del state["entries"]
    snapshot.write_text(json.dumps(state))
    assert restart_and_observe() == before

    snapshot.write_text("{ not json")
    assert restart_and_observe() == before
    assert log.read_bytes() == log_bytes
    assert json.loads(snapshot.read_text())["format"] == 5


# --- tenants and verbs -------------------------------------------------------


def test_an_item_id_resolves_only_inside_its_tenant(daemon):
    """C13, reads: another tenant's item id is not found, by any read."""
    owner = Mcp(daemon.address, token="token-a")
    other = Mcp(daemon.address, token="token-b")
    text = write(owner, "notes/a.md", "tenant a's body")
    write(owner, "notes/a.md", "tenant a's second body")
    media = register(daemon, owner, "media/a.bin", b"tenant a bytes")

    for address in ({"item_id": text["item_id"]}, {"item_id": text["item_id"], "version": 1}):
        assert other.call("text_read", address)["outcome"] == "not_found"
    assert other.call("media_stat", {"item_id": media["item_id"]})["outcome"] == "not_found"
    assert (
        other.call("media_read", {"item_id": media["item_id"], "start": 0, "end": 1})["outcome"]
        == "not_found"
    )
    assert other.call("item_history", {"item_id": text["item_id"]})["outcome"] == "not_found"


def test_history_needs_only_a_read_grant(daemon):
    """C13, verbs: listing versions is a read."""
    writer = Mcp(daemon.address, token="token-a")
    reader = Mcp(daemon.address, token="token-a-read")
    receipt = write(writer, "notes/a.md", "body")
    history = reader.call("item_history", {"item_id": receipt["item_id"]})
    assert history["outcome"] == "served" and history["total"] == 1
    old = reader.call("text_read", {"item_id": receipt["item_id"], "version": 1})
    assert old["item"]["body"] == "body"


# --- a past value is vouched for or refused ---------------------------------


def _checksum(record: dict) -> str:
    """The checksum a format 1 record carries inside itself: SHA-256 over the
    compact JSON of the record with an empty checksum, fields in their stored
    order. The crafted-record tests below write such records."""
    copy = dict(record, checksum="")
    text = json.dumps(copy, ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(text.encode()).hexdigest()


@pytest.mark.data_files
def test_a_past_value_that_cannot_be_vouched_for_is_refused(daemon, client, tmp_path):
    """V-7: the record at a version's position must sit there, match its
    checksum and carry that item's version. Otherwise the read is refused as
    maintenance: never an empty body, never another version's body.

    Each damage is undone afterwards and the same address reads again, so
    the refusal is shown to come from the damage and from nothing else.
    """
    receipt = write(client, "notes/a.md", "the first body")
    write(client, "notes/a.md", "the second body")
    address = {"item_id": receipt["item_id"], "version": 1}
    log = tmp_path / "tenant-a" / "log.jsonl"
    lines = log.read_text().splitlines()
    header, text = split_log_line(lines[0])
    assert log_line(header, text, resum=True) == lines[0], "the test must reproduce the line"

    def compact(record: dict) -> str:
        return json.dumps(record, ensure_ascii=False, separators=(",", ":"))

    def with_first_line(line: str) -> None:
        log.write_text("\n".join([line, *lines[1:]]) + "\n")

    def restore() -> None:
        log.write_text("\n".join(lines) + "\n")

    # The record's bytes changed and the checksum beside them left alone.
    changed = json.loads(text)
    changed["domain"] = "a domain that was never written"
    tampered = log_line(header, compact(changed), resum=False)
    # The next two keep a valid checksum: a broken one would hide the check
    # each of them is there to show.
    elsewhere = json.loads(text)
    elsewhere["effects"][0]["item_id"] = "another-item"
    other_item = log_line(header, compact(elsewhere), resum=True)
    later = json.loads(text)
    later["position"] = 2
    moved_on = log_line(dict(header, position=2), compact(later), resum=True)

    for damage, record in (
        ("checksum", tampered),
        ("no such item in the record", other_item),
        ("position", moved_on),
    ):
        with_first_line(record)
        assert error_code(client, "text_read", address) == "maintenance", damage
        # The current version is served from the materialized state.
        current = client.call("text_read", {"item_id": receipt["item_id"]})
        assert current["item"]["body"] == "the second body", damage
        restore()
        again = client.call("text_read", address)
        assert again["item"]["body"] == "the first body", damage


# --- move and delete records, as the log spells them ----------------------
#
# These tests write the records the way the commit path spells them: a move
# is a put_node with the same item id, a new path, the same value and the
# next version; a delete is a delete_node carrying the tombstone version.
# They pin what the fold, the read face and the keyword index make of those
# records, and that a log holding them is read back after a restart.
# `test_the_tools_write_the_spelling_the_log_tests_assume` ties the spelling
# to what the tools actually write.


def _append_records(log, effects_by_record: list[tuple[str, str, dict, dict]]) -> None:
    """Append one record per (kind, path, payload, effect) after the log's tail."""
    lines = log.read_text().splitlines()
    for kind, path, payload, effect in effects_by_record:
        position = len(lines) + 1
        record = {
            "position": position,
            "operation_id": None,
            "fingerprint": f"crafted-{position}",
            "batch": [
                {
                    "kind": kind,
                    "item_id": effect["item_id"],
                    "path": path,
                    "payload": payload,
                    "based_on": None,
                }
            ],
            "attribution": [
                {
                    "initiated_by": "agent-a",
                    "intent": f"tool:{kind}",
                    "occurred_at": "unix:1",
                    "parent_tx": None,
                }
            ],
            "effects": [effect],
            "receipt": {
                "item_id": effect["item_id"],
                "position": position,
                "version": effect["version"],
                "warnings": [],
            },
            "checksum": "",
        }
        record["checksum"] = _checksum(record)
        lines.append(json.dumps(record, ensure_ascii=False, separators=(",", ":")))
    log.write_text("\n".join(lines) + "\n")


@pytest.mark.data_files
def test_move_and_delete_records_fold_read_and_search(tmp_path):
    """C1, C3, C5, C7, C8 and C11 on the read side, with crafted records."""
    build_binary()
    server = Daemon(tmp_path)
    client = Mcp(server.address)
    moved = write(client, "a.md", "alpha needle")
    moved = write(client, "a.md", "alpha needle again")
    gone = write(client, "b.md", "beta needle")
    server.stop()

    log = tmp_path / "tenant-a" / "log.jsonl"
    _append_records(
        log,
        [
            (
                "item_move",
                "a.md",
                {"form": "move", "to": "moved/a.md"},
                {
                    "op": "put_node",
                    "item_id": moved["item_id"],
                    "path": "moved/a.md",
                    "version": 3,
                    "value": {"kind": "text", "body": "alpha needle again"},
                },
            ),
            (
                "item_delete",
                "b.md",
                {"form": "delete"},
                {"op": "delete_node", "item_id": gone["item_id"], "path": "b.md", "version": 2},
            ),
        ],
    )

    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        # The move: same item, new path, next version, same body.
        assert client.call("text_read", {"path": "a.md"}) == {
            "outcome": "not_found",
            "path": "a.md",
        }
        there = client.call("text_read", {"path": "moved/a.md"})
        assert there["item"]["item_id"] == moved["item_id"]
        assert (there["item"]["version"], there["item"]["body"]) == (3, "alpha needle again")
        history = client.call("item_history", {"item_id": moved["item_id"]})
        assert [(e["change"], e["path"]) for e in history["entries"]] == [
            ("moved", "moved/a.md"),
            ("written", "a.md"),
            ("created", "a.md"),
        ]
        assert history["entries"][0]["intent"] == "tool:item_move"

        # The delete: nothing at the path, a tombstone by item id, the past
        # still readable, nothing beyond the tombstone.
        assert client.call("text_read", {"path": "b.md"})["outcome"] == "not_found"
        listed = client.call("item_list", {})
        assert [item["path"] for item in listed["items"]] == ["moved/a.md"]
        tombstone = {
            "outcome": "deleted",
            "item_id": gone["item_id"],
            "version": 2,
            "path": "b.md",
            "position": 5,
        }
        assert client.call("text_read", {"item_id": gone["item_id"]}) == tombstone
        assert client.call("text_read", {"item_id": gone["item_id"], "version": 2}) == tombstone
        past = client.call("text_read", {"item_id": gone["item_id"], "version": 1})
        assert past["item"]["body"] == "beta needle"
        assert (past["latest_version"], past["deleted"]) == (2, True)
        beyond = client.call("text_read", {"item_id": gone["item_id"], "version": 3})
        assert beyond["outcome"] == "not_found"
        history = client.call("item_history", {"item_id": gone["item_id"]})
        assert [e["change"] for e in history["entries"]] == ["deleted", "created"]
        assert (history["latest_version"], history["deleted"]) == (2, True)
        assert client.call("item_history", {"path": "b.md"})["outcome"] == "not_found"

        # Search follows both: the deleted body is gone, the moved one is at
        # its new path and version, by keyword and by literal.
        for mode in ("keyword", "literal"):
            found = client.call("search", {"query": "needle", "mode": mode})
            assert [(h["path"], h["version"]) for h in found["hits"]] == [("moved/a.md", 3)], mode
            assert found["total"] == 1, mode
            assert client.call("search", {"query": "beta", "mode": mode})["total"] == 0, mode
        old_prefix = client.call("search", {"query": "needle", "prefix": "a.md"})
        assert old_prefix["total"] == 0

        # The freed path takes a new item.
        again = write(client, "b.md", "beta returns")
        assert again["item_id"] != gone["item_id"] and again["version"] == 1
    finally:
        server.stop()


@pytest.mark.data_files
def test_media_tombstones_answer_by_kind_and_keep_their_bytes(tmp_path):
    """C8 and C10 after a delete: a media tombstone is deleted for the media
    reads and wrong_kind for the text read; its earlier version still names
    and yields its bytes."""
    build_binary()
    server = Daemon(tmp_path)
    client = Mcp(server.address)
    data = b"media bytes 0123456789"
    media = register(server, client, "media/m.bin", data)
    text = write(client, "notes/t.md", "a text item")
    server.stop()

    _append_records(
        tmp_path / "tenant-a" / "log.jsonl",
        [
            (
                "item_delete",
                "media/m.bin",
                {"form": "delete"},
                {
                    "op": "delete_node",
                    "item_id": media["item_id"],
                    "path": "media/m.bin",
                    "version": 2,
                },
            ),
            (
                "item_delete",
                "notes/t.md",
                {"form": "delete"},
                {
                    "op": "delete_node",
                    "item_id": text["item_id"],
                    "path": "notes/t.md",
                    "version": 2,
                },
            ),
        ],
    )
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        tombstone = {
            "outcome": "deleted",
            "item_id": media["item_id"],
            "version": 2,
            "path": "media/m.bin",
            # Like every read, the reply names the position the read saw.
            "position": 4,
        }
        assert client.call("media_stat", {"item_id": media["item_id"]}) == tombstone
        ranged = client.call("media_read", {"item_id": media["item_id"], "start": 0, "end": 1})
        assert ranged == tombstone
        assert client.call("text_read", {"item_id": media["item_id"]}) == {
            "outcome": "wrong_kind",
            "actual": "media",
        }
        assert client.call("media_stat", {"item_id": text["item_id"]}) == {
            "outcome": "wrong_kind",
            "actual": "text",
        }
        assert client.call("media_stat", {"path": "media/m.bin"})["outcome"] == "not_found"

        past = client.call("media_stat", {"item_id": media["item_id"], "version": 1})
        assert past["item"]["digest"] == digest_of(data)
        assert (past["latest_version"], past["deleted"]) == (2, True)
        resolved = client.call(
            "media_read",
            {"item_id": media["item_id"], "version": 1, "start": 0, "end": len(data) - 1},
        )
        assert (resolved["deleted"], resolved["digest"]) == (True, digest_of(data))
        status, _, body = content_call(server, "GET", resolved["digest"])
        assert (status, body) == (200, data)
    finally:
        server.stop()


# --- the write tools ------------------------------------------------------------


def _last_record(tmp_path) -> dict:
    return last_log_record(tmp_path)


@pytest.mark.data_files
def test_the_tools_write_the_spelling_the_log_tests_assume(client, tmp_path):
    """The line a write leaves, in format 5: a header with the checksum of
    the record's bytes, and a record that names its domain and schema
    version. A member that holds nothing is left out: the operation id of a
    write asked under none, the base version of a write that named none, an
    empty list of warnings. The first version of a text is kept whole; a
    version after it is kept as the parts it changed, laid on the record
    that holds the version before, and a move changes no part."""
    receipt = write(client, "a.md", "body")
    log = tmp_path / "tenant-a" / "log.jsonl"
    header, text = split_log_line(log.read_text().splitlines()[-1])
    assert list(header) == ["format", "position", "checksum"]
    assert (header["format"], header["position"]) == (5, 1)
    assert header["checksum"] == "sha256:" + hashlib.sha256(text.encode()).hexdigest()
    record = _last_record(tmp_path)
    assert sorted(record) == [
        "attribution",
        "batch",
        "domain",
        "effects",
        "fingerprint",
        "position",
        "receipt",
        "schema_version",
    ]
    assert (record["position"], record["domain"], record["schema_version"]) == (1, "default", 0)
    assert sorted(record["batch"][0]) == ["kind", "payload", "target"]
    assert record["effects"] == [
        {
            "op": "put_node",
            "item_id": receipt["item_id"],
            "path": "a.md",
            "version": 1,
            "value": {"kind": "text", "body": "body"},
        }
    ]
    assert record["receipt"] == {
        "position": 1,
        "settled": [{"as": "item", "item_id": receipt["item_id"], "version": 1}],
    }

    moved = client.call("item_move", {"from": "a.md", "to": "b.md"})
    assert moved["outcome"] == "applied", moved
    record = _last_record(tmp_path)
    asked = record["batch"][0]
    assert asked["kind"] == "item_move"
    assert asked["target"]["by"] == "path"
    assert asked["target"]["path"] == "a.md"
    assert asked["payload"] == {"form": "move", "to": "b.md"}
    assert record["effects"] == [
        {
            "op": "put_node",
            "item_id": receipt["item_id"],
            "path": "b.md",
            "version": 2,
            "value": {"kind": "text_patch", "base": 1, "edits": []},
        }
    ]
    assert record["attribution"][0]["intent"] == "tool:item_move"

    appended = client.call(
        "text_append", {"path": "b.md", "addition": ", more", "operation_id": "op-append"}
    )
    assert appended["outcome"] == "applied", appended
    header, _ = split_log_line(log.read_text().splitlines()[-1])
    assert list(header) == ["format", "position", "operation_id", "checksum"]
    assert header["operation_id"] == "op-append"
    record = _last_record(tmp_path)
    assert (record["operation_id"], record["receipt"]["operation_id"]) == ("op-append", "op-append")
    assert record["effects"][0]["value"] == {
        "kind": "text_patch",
        "base": 2,
        "edits": [{"start": 4, "old_len": 0, "text": ", more"}],
    }
    rewritten = client.call("text_write", {"path": "b.md", "body": "all new", "based_on": 3})
    assert rewritten["outcome"] == "applied", rewritten
    record = _last_record(tmp_path)
    assert record["batch"][0]["based_on"] == 3
    assert record["effects"][0]["value"] == {
        "kind": "text",
        "body": "all new",
        "changed": [{"start": 0, "old_len": 10, "new_len": 7}],
    }

    deleted = client.call("item_delete", {"path": "b.md"})
    assert deleted["outcome"] == "applied", deleted
    record = _last_record(tmp_path)
    assert record["batch"][0]["kind"] == "item_delete"
    assert record["batch"][0]["payload"] == {"form": "delete"}
    assert record["effects"] == [
        {"op": "delete_node", "item_id": receipt["item_id"], "path": "b.md", "version": 5}
    ]
    assert record["receipt"]["settled"] == [
        {"as": "item", "item_id": receipt["item_id"], "version": 5}
    ]


@pytest.mark.data_files
def test_moving_onto_itself_is_unchanged_and_writes_nothing(client, tmp_path):
    """C4: the requested state already holds; the reply says so and the log
    does not grow."""
    receipt = write(client, "a.md", "body")
    log = tmp_path / "tenant-a" / "log.jsonl"
    before = log.read_bytes()
    same = client.call("item_move", {"from": "a.md", "to": "a.md", "operation_id": "same"})
    assert same == {
        "outcome": "unchanged",
        "item_id": receipt["item_id"],
        "version": 1,
        "position": receipt["position"],
    }
    assert log.read_bytes() == before


def test_a_read_grant_cannot_move_or_delete(daemon):
    """C13, verbs: moving and deleting are writes."""
    writer = Mcp(daemon.address, token="token-a")
    reader = Mcp(daemon.address, token="token-a-read")
    write(writer, "notes/a.md", "body")
    assert error_code(reader, "item_move", {"from": "notes/a.md", "to": "b.md"}) == "no_grant"
    assert error_code(reader, "item_delete", {"path": "notes/a.md"}) == "no_grant"
    assert writer.call("text_read", {"path": "notes/a.md"})["item"]["version"] == 1


@pytest.mark.data_files
def test_moves_and_deletes_replay_by_operation_id(client, tmp_path):
    """C15: the same operation id returns the original receipt and appends
    nothing; reused for another request it conflicts."""
    write(client, "a.md", "a")
    write(client, "c.md", "c")
    log = tmp_path / "tenant-a" / "log.jsonl"
    first = client.call("item_move", {"from": "a.md", "to": "b.md", "operation_id": "mv"})
    lines = len(log.read_text().splitlines())
    again = client.call("item_move", {"from": "a.md", "to": "b.md", "operation_id": "mv"})
    assert again == {"outcome": "replayed", "receipt": first["receipt"]}
    other = client.call("item_move", {"from": "c.md", "to": "d.md", "operation_id": "mv"})
    assert other["outcome"] == "conflict"
    deleted = client.call("item_delete", {"path": "b.md", "operation_id": "rm"})
    replayed = client.call("item_delete", {"path": "b.md", "operation_id": "rm"})
    assert replayed == {"outcome": "replayed", "receipt": deleted["receipt"]}
    assert len(log.read_text().splitlines()) == lines + 1
