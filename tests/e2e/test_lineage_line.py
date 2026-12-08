"""End-to-end tests for the lineage line: writes that say where their text came from.

Every test drives the real daemon over HTTP and checks the real files it
leaves. Each one names the acceptance criterion it proves. The expected
values come from the requests themselves and from a data directory the
third run's program wrote, never from this program's own output.
"""

from __future__ import annotations

import json
import shutil

import pytest
from support import REPO, Daemon, Mcp, build_binary
from test_media_line import digest_of, put_bytes

THIRD_RUN = REPO / "tests" / "e2e" / "fixtures" / "third-slice-data"


def start(tmp_path, **env) -> Daemon:
    build_binary()
    return Daemon(tmp_path, extra_env={key: str(value) for key, value in env.items()})


@pytest.fixture()
def daemon(tmp_path):
    server = start(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


def log_bytes(tmp_path) -> bytes:
    return (tmp_path / "tenant-a" / "log.jsonl").read_bytes()


def last_record(tmp_path) -> dict:
    return json.loads(log_bytes(tmp_path).decode().splitlines()[-1])


def write(client, path: str, body: str, derived_from: dict | None = None, **extra) -> dict:
    arguments = {"path": path, "body": body, **extra}
    if derived_from is not None:
        arguments["derived_from"] = derived_from
    return client.call("text_write", arguments)


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def register(daemon, client, path: str, data: bytes) -> dict:
    put_bytes(daemon, data)
    result = client.call(
        "media_write",
        {
            "path": path,
            "media_type": "audio/wav",
            "size": len(data),
            "digest": digest_of(data),
        },
    )
    return applied(result)


def claim(*sources: dict, kind: str = "summary") -> dict:
    return {"kind": kind, "processor": "agent-a", "sources": list(sources)}


def cite(receipt: dict, version: int | None = None, **extra) -> dict:
    return {"item_id": receipt["item_id"], "version": version or receipt["version"], **extra}


def refusal(client, tool: str, arguments: dict) -> str:
    """The code a refused call answers with, whether the face or the kernel refused it."""
    is_error, payload = client.call_raw(tool, arguments)
    if is_error:
        return payload["code"]
    assert payload["outcome"] == "rejected", payload
    assert len(payload["violations"]) == 1, payload
    return payload["violations"][0]["code"]


# --- C2: a derived write lands with its provenance ------------------------


def test_a_write_citing_a_text_range_and_a_media_range_is_applied(daemon, client, tmp_path):
    """C2 (write part): a text version with a byte range and a media version with a ms range."""
    note = applied(write(client, "notes/source.md", "the harbor at dawn"))
    clip = register(daemon, client, "media/clip.wav", b"RIFF....WAVEfmt 0123456789")
    receipt = applied(
        write(
            client,
            "notes/derived.md",
            "dawn at the harbor",
            claim(
                cite(note, range={"unit": "bytes", "start": 4, "end": 9}),
                cite(clip, range={"unit": "ms", "start": 0, "end": 1500}),
                kind="transcript",
            ),
        )
    )

    effect = last_record(tmp_path)["effects"][0]
    assert effect["item_id"] == receipt["item_id"]
    [record] = effect["value"]["derivations"]
    assert (record["kind"], record["processor"]) == ("transcript", "agent-a")
    assert record["span"] == {"start": 0, "end": len(b"dawn at the harbor") - 1}
    assert [(c["item_id"], c["version"], c["range"]) for c in record["citations"]] == [
        (note["item_id"], 1, {"unit": "bytes", "start": 4, "end": 9}),
        (clip["item_id"], 1, {"unit": "ms", "start": 0, "end": 1500}),
    ]


# --- C3: what admission refuses, and that a refusal leaves nothing --------


@pytest.fixture()
def sources(daemon, client):
    """A text at version 2 whose version 1 is longer, a media item, and a deleted text."""
    first = applied(write(client, "notes/source.md", "héllo wörld, version one"))
    applied(write(client, "notes/source.md", "v2"))
    clip = register(daemon, client, "media/clip.wav", b"0123456789")
    gone = applied(write(client, "notes/gone.md", "soon deleted"))
    deleted = client.call("item_delete", {"path": "notes/gone.md"})
    assert deleted["outcome"] == "applied", deleted
    return {"text": first, "media": clip, "gone": gone}


REFUSALS = {
    # name: (citation built from the sources, expected code)
    "unknown id": (lambda s: {"item_id": "no-such-item", "version": 1}, "source_not_found"),
    "version past the latest": (lambda s: cite(s["text"], 3), "source_not_found"),
    "tombstone version": (lambda s: cite(s["gone"], 2), "source_not_found"),
    "text range past the end": (
        lambda s: cite(s["text"], 1, range={"unit": "bytes", "start": 0, "end": 99}),
        "range_invalid",
    ),
    "text range off a character boundary": (
        lambda s: cite(s["text"], 1, range={"unit": "bytes", "start": 2, "end": 4}),
        "range_invalid",
    ),
    "text range in ms": (
        lambda s: cite(s["text"], 1, range={"unit": "ms", "start": 0, "end": 1}),
        "range_invalid",
    ),
    "text range in pages": (
        lambda s: cite(s["text"], 1, range={"unit": "pages", "start": 0, "end": 0}),
        "range_invalid",
    ),
    "media byte range past its size": (
        lambda s: cite(s["media"], 1, range={"unit": "bytes", "start": 5, "end": 10}),
        "range_invalid",
    ),
    "at past the end of the text": (
        lambda s: cite(s["text"], 1, at={"start": 0, "end": 40}),
        "range_invalid",
    ),
}


@pytest.mark.parametrize("name", list(REFUSALS))
def test_a_citation_without_ground_is_refused_and_leaves_nothing(client, sources, tmp_path, name):
    """C3: each refusal is named, the log keeps its bytes and the target stays absent."""
    build, expected = REFUSALS[name]
    before = log_bytes(tmp_path)
    arguments = {
        "path": "notes/derived.md",
        "body": "derived",
        "derived_from": claim(build(sources)),
    }
    assert refusal(client, "text_write", arguments) == expected
    assert log_bytes(tmp_path) == before
    assert client.call("text_read", {"path": "notes/derived.md"})["outcome"] == "not_found"


def test_a_past_version_and_a_deleted_items_past_version_are_citable(client, sources):
    """C3's other side: version 1 of a rewritten text, and of a deleted one, ground a write."""
    text_range = cite(sources["text"], 1, range={"unit": "bytes", "start": 0, "end": 12})
    applied(write(client, "notes/a.md", "x", claim(text_range)))
    applied(write(client, "notes/b.md", "x", claim(cite(sources["gone"], 1))))


def test_an_empty_source_list_is_an_invalid_request(client, tmp_path):
    """C3: `sources` must name at least one source; the face refuses before the kernel."""
    before = log_bytes(tmp_path) if (tmp_path / "tenant-a" / "log.jsonl").exists() else b""
    arguments = {"path": "notes/derived.md", "body": "x", "derived_from": claim()}
    assert refusal(client, "text_write", arguments) == "invalid_request"
    after = log_bytes(tmp_path) if (tmp_path / "tenant-a" / "log.jsonl").exists() else b""
    assert after == before


# --- C4: the citation limit ------------------------------------------------


def test_the_citation_limit_counts_every_citation_on_the_item(tmp_path):
    """C4: limit 4 takes four; refuses five, and three plus an append of two."""
    server = start(tmp_path, ENGRAM_SOURCES_PER_ITEM=4)
    try:
        client = Mcp(server.address)
        source = applied(write(client, "notes/source.md", "source"))
        applied(write(client, "notes/four.md", "x", claim(*[cite(source)] * 4)))

        five = {"path": "notes/five.md", "body": "x", "derived_from": claim(*[cite(source)] * 5)}
        assert refusal(client, "text_write", five) == "too_many_sources"

        three = applied(write(client, "notes/three.md", "abc", claim(*[cite(source)] * 3)))
        before = log_bytes(tmp_path)
        append = {
            "path": "notes/three.md",
            "addition": "de",
            "derived_from": claim(*[cite(source)] * 2),
        }
        assert refusal(client, "text_append", append) == "too_many_sources"
        assert log_bytes(tmp_path) == before
        read = client.call("text_read", {"path": "notes/three.md"})
        assert (read["item"]["body"], read["item"]["version"]) == ("abc", three["version"])
    finally:
        server.stop()


# --- C5 (write part): appends and overwrites --------------------------------


def test_appends_add_or_keep_records_and_a_plain_overwrite_clears_them(client, tmp_path):
    """C5 (write part): a claimed append adds a record over the addition, `at` made absolute."""
    source = applied(write(client, "notes/source.md", "source text"))
    applied(write(client, "notes/d.md", "abc", claim(cite(source))))

    claimed = cite(source, at={"start": 1, "end": 2})
    applied(
        client.call(
            "text_append", {"path": "notes/d.md", "addition": "def", "derived_from": claim(claimed)}
        )
    )
    records = last_record(tmp_path)["effects"][0]["value"]["derivations"]
    assert len(records) == 2
    assert records[1]["span"] == {"start": 3, "end": 5}, "the record covers the addition"
    assert records[1]["citations"][0]["at"] == {"start": 4, "end": 5}, (
        "`at` is relative to the body"
    )

    applied(client.call("text_append", {"path": "notes/d.md", "addition": "g"}))
    assert last_record(tmp_path)["effects"][0]["value"]["derivations"] == records

    applied(write(client, "notes/d.md", "plain"))
    assert "derivations" not in last_record(tmp_path)["effects"][0]["value"]

    moved = client.call("item_move", {"from": "notes/source.md", "to": "archive/source.md"})
    assert moved["outcome"] == "applied", moved


# --- C11: replay ---------------------------------------------------------------


def test_a_claimed_write_replays_and_a_changed_citation_conflicts(client, tmp_path):
    """C11: same operation id and request replays without a record; another citation conflicts."""
    source = applied(write(client, "notes/source.md", "one"))
    applied(write(client, "notes/source.md", "two"))
    first = write(client, "notes/d.md", "x", claim(cite(source, 1)), operation_id="op-d")
    receipt = applied(first)
    before = log_bytes(tmp_path)

    again = write(client, "notes/d.md", "x", claim(cite(source, 1)), operation_id="op-d")
    assert again["outcome"] == "replayed", again
    assert again["receipt"] == receipt
    assert log_bytes(tmp_path) == before

    changed = write(client, "notes/d.md", "x", claim(cite(source, 2)), operation_id="op-d")
    assert changed["outcome"] == "conflict", changed
    assert log_bytes(tmp_path) == before


def test_the_third_runs_operation_ids_still_replay(tmp_path):
    """C11: every write the third run's program recorded replays on this program, log unchanged."""
    data = tmp_path / "data"
    shutil.copytree(THIRD_RUN / "data", data)
    calls = json.loads((THIRD_RUN / "calls.json").read_text())
    logs = {
        tenant: (data / tenant / "log.jsonl").read_bytes() for tenant in ("tenant-a", "tenant-b")
    }
    server = start(data)
    try:
        writes = [call for call in calls if "operation_id" in call["arguments"]]
        assert len(writes) == 9
        for call in writes:
            reply = Mcp(server.address, token=call["token"]).call(call["tool"], call["arguments"])
            assert reply["outcome"] == "replayed", (call["arguments"], reply)
            assert reply["receipt"] == call["reply"]["receipt"]
        reader = Mcp(server.address)
        alpha = reader.call("text_read", {"path": "notes/alpha.md"})["item"]["body"]
        assert alpha == "Alpha note about the harbor, revised. The tide table is attached."
        first = reader.call(
            "text_read", {"item_id": writes[0]["reply"]["receipt"]["item_id"], "version": 1}
        )
        assert first["item"]["body"] == "Alpha note about the harbor."
    finally:
        server.stop()
    for tenant, before in logs.items():
        assert (data / tenant / "log.jsonl").read_bytes() == before
