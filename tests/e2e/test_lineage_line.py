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
from support import REPO, TOOLS, Daemon, Mcp, build_binary, last_log_record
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
    return last_log_record(tmp_path)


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


@pytest.mark.data_files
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


@pytest.mark.data_files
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


@pytest.mark.data_files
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


@pytest.mark.data_files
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


@pytest.mark.data_files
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


@pytest.mark.data_files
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


# --- C2 (read part), C5 (read part), C6: provenance read back ----------------


def lineage(client, direction: str, **address) -> dict:
    result = client.call("item_lineage", {"direction": direction, **address})
    assert result["outcome"] == "served", result
    return result


def sources_of(client, **address) -> list[dict]:
    return lineage(client, "sources", **address)["sources"]


def test_a_derived_text_reads_back_as_derived_with_both_sources_current(daemon, client):
    """C2 (read part): origin, sources_total, and both citations with their states."""
    note = applied(write(client, "notes/source.md", "the harbor at dawn"))
    clip = register(daemon, client, "media/clip.wav", b"RIFF....WAVEfmt 0123456789")
    applied(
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
    read = client.call("text_read", {"path": "notes/derived.md"})
    assert (read["origin"], read["sources_total"]) == ("derived", 2)
    rows = sources_of(client, path="notes/derived.md")
    assert [
        (r["kind"], r["processor"], r["item_id"], r["version"], r["range"], r["state"])
        for r in rows
    ] == [
        (
            "transcript",
            "agent-a",
            note["item_id"],
            1,
            {"unit": "bytes", "start": 4, "end": 9},
            "current",
        ),
        (
            "transcript",
            "agent-a",
            clip["item_id"],
            1,
            {"unit": "ms", "start": 0, "end": 1500},
            "current",
        ),
    ]
    assert [r["source_kind"] for r in rows] == ["text", "media"]


def test_a_citation_turns_stale_stays_current_when_moved_and_shows_source_deleted(client):
    """C6: three states; the derived version stays; the cited text still reads."""
    rewritten = applied(write(client, "notes/rewritten.md", "first take"))
    moved = applied(write(client, "notes/moved.md", "will move"))
    deleted = applied(write(client, "notes/deleted.md", "will go"))
    derived = applied(
        write(client, "notes/d.md", "x", claim(cite(rewritten), cite(moved), cite(deleted)))
    )

    applied(write(client, "notes/rewritten.md", "second take"))
    applied(client.call("item_move", {"from": "notes/moved.md", "to": "archive/moved.md"}))
    applied(client.call("item_delete", {"path": "notes/deleted.md"}))

    rows = sources_of(client, path="notes/d.md")
    assert [(r["state"], r["latest_version"]) for r in rows] == [
        ("stale", 2),
        ("current", 2),
        ("source_deleted", 2),
    ]
    assert rows[1]["source_path"] == "archive/moved.md"
    assert "source_path" not in rows[2], "a deleted source has no path now"
    old = client.call("text_read", {"item_id": deleted["item_id"], "version": 1})
    assert old["item"]["body"] == "will go"
    assert client.call("text_read", {"path": "notes/d.md"})["item"]["version"] == derived["version"]


def test_appended_and_overwritten_provenance_reads_back_by_version(client):
    """C5 (read part): two records after an append; a plain write clears; versions keep theirs."""
    source = applied(write(client, "notes/source.md", "source text"))
    first = applied(write(client, "notes/d.md", "abc", claim(cite(source))))
    claimed = cite(source, at={"start": 1, "end": 2})
    applied(
        client.call(
            "text_append",
            {"path": "notes/d.md", "addition": "def", "derived_from": claim(claimed, kind="note")},
        )
    )
    rows = sources_of(client, path="notes/d.md")
    assert [(r["kind"], r.get("span"), r.get("at")) for r in rows] == [
        ("summary", {"start": 0, "end": 2}, None),
        ("note", {"start": 3, "end": 5}, {"start": 4, "end": 5}),
    ]

    applied(client.call("item_move", {"from": "notes/d.md", "to": "notes/e.md"}))
    assert sources_of(client, path="notes/e.md") == rows, "a move keeps the provenance"

    applied(write(client, "notes/e.md", "plain"))
    now = lineage(client, "sources", path="notes/e.md")
    assert (now["origin"], now["sources"], now["total"]) == ("original", [], 0)
    read = client.call("text_read", {"path": "notes/e.md"})
    assert (read["origin"], read["sources_total"]) == ("original", 0)
    second = sources_of(client, item_id=first["item_id"], version=2)
    assert second == rows, "the version before the overwrite keeps its records"


# --- C7: who was derived from an item ---------------------------------------


def test_derived_lists_current_citers_and_drops_those_that_stop_citing(client):
    """C7: rows with kind, processor, cites and state; by version; drop-outs; a deleted source."""
    source = applied(write(client, "notes/source.md", "one"))
    applied(write(client, "notes/source.md", "two"))
    a = applied(write(client, "notes/a.md", "x", claim(cite(source, 1), kind="summary")))
    b = applied(write(client, "notes/b.md", "x", claim(cite(source, 2), kind="transcript")))
    c = applied(write(client, "notes/c.md", "x", claim(cite(source, 2))))

    rows = lineage(client, "derived", path="notes/source.md")["derived"]
    by_id = {r["item_id"]: r for r in rows}
    assert set(by_id) == {a["item_id"], b["item_id"], c["item_id"]}
    assert (by_id[a["item_id"]]["kind"], by_id[a["item_id"]]["state"]) == ("summary", "stale")
    assert by_id[b["item_id"]]["cites"] == [{"version": 2}]
    assert by_id[b["item_id"]]["state"] == "current"
    assert by_id[b["item_id"]]["processor"] == "agent-a"

    only_one = lineage(client, "derived", item_id=source["item_id"], version=1)["derived"]
    assert [r["item_id"] for r in only_one] == [a["item_id"]]

    applied(write(client, "notes/b.md", "plain now"))
    applied(client.call("item_delete", {"path": "notes/c.md"}))
    left = lineage(client, "derived", item_id=source["item_id"])["derived"]
    assert [r["item_id"] for r in left] == [a["item_id"]]

    applied(client.call("item_delete", {"path": "notes/source.md"}))
    gone = lineage(client, "derived", item_id=source["item_id"])
    assert [(r["item_id"], r["state"]) for r in gone["derived"]] == [
        (a["item_id"], "source_deleted")
    ]


def test_derived_pages_follow_next_without_repeats_or_gaps(client):
    """C7: more rows than the limit; following next reads total rows, each once."""
    source = applied(write(client, "notes/source.md", "one"))
    for n in range(7):
        applied(write(client, f"notes/d{n}.md", "x", claim(cite(source))))
    seen, cursor, total = [], None, None
    while True:
        arguments = {"item_id": source["item_id"], "limit": 3}
        if cursor:
            arguments["cursor"] = cursor
        page = lineage(client, "derived", **arguments)
        assert len(page["derived"]) <= 3
        assert page["partial"] == ("next" in page)
        seen += [r["item_id"] for r in page["derived"]]
        total = page["total"]
        cursor = page.get("next")
        if cursor is None:
            break
    assert len(seen) == total == 7
    assert len(set(seen)) == 7
    over = {"direction": "derived", "item_id": source["item_id"], "limit": 201}
    assert refusal(client, "item_lineage", over) == "limit_too_large"


# --- C12: tenants and attribution -----------------------------------------------


def test_another_tenants_ids_read_as_unknown_and_processor_is_not_the_initiator(daemon, client):
    """C12: A's ids are unknown to B; lineage needs only read; processor is not the initiator."""
    a_note = applied(write(client, "notes/a.md", "tenant a"))
    b = Mcp(daemon.address, token="token-b")
    foreign = {"path": "notes/b.md", "body": "x", "derived_from": claim(cite(a_note))}
    unknown = {
        "path": "notes/b.md",
        "body": "x",
        "derived_from": claim({"item_id": "never-minted", "version": 1}),
    }
    foreign_reply = b.call("text_write", foreign)
    unknown_reply = b.call("text_write", unknown)
    assert foreign_reply["violations"][0]["code"] == unknown_reply["violations"][0]["code"]
    assert foreign_reply["violations"][0]["code"] == "source_not_found"
    shape = foreign_reply["violations"][0]["message"].replace(a_note["item_id"], "ID")
    assert shape == unknown_reply["violations"][0]["message"].replace("never-minted", "ID")

    other = b.call("item_lineage", {"direction": "sources", "item_id": a_note["item_id"]})
    assert other["outcome"] == "not_found"

    derived = applied(
        write(client, "notes/d.md", "x", {**claim(cite(a_note)), "processor": "ocr-engine-9"})
    )
    reader = Mcp(daemon.address, token="token-a-read")
    rows = reader.call("item_lineage", {"direction": "sources", "item_id": derived["item_id"]})
    assert rows["outcome"] == "served"
    assert rows["sources"][0]["processor"] == "ocr-engine-9"
    history = client.call("item_history", {"item_id": derived["item_id"]})
    assert {entry["initiated_by"] for entry in history["entries"]} == {"agent-a"}


# --- C13: the tool face -----------------------------------------------------------


def test_the_face_carries_item_lineage_and_says_what_provenance_means(client):
    """C13: item_lineage is on the face, among the tools the contract lists;
    the descriptions carry the promises."""
    tools = {tool["name"]: tool for tool in client.tools()}
    assert list(tools) == TOOLS and "item_lineage" in tools
    write_text = tools["text_write"]["description"]
    assert "does not verify it" in write_text
    assert "clears its provenance" in write_text
    lineage_text = tools["item_lineage"]["description"]
    for state in ("current:", "stale:", "source_deleted:"):
        assert state in lineage_text


# --- C8, C9, C10 (index part): search by origin, hits that point back ---------


def search(client, query: str, **extra) -> dict:
    result = client.call("search", {"query": query, **extra})
    assert result["outcome"] == "served", result
    return result


@pytest.mark.parametrize("mode", ["keyword", "literal"])
def test_a_hit_in_a_transcript_carries_the_citation_of_its_own_paragraph(daemon, client, mode):
    """C8: the hit keeps the transcript's address and carries only the second citation."""
    audio = register(daemon, client, "media/talk.wav", b"RIFF....WAVEfmt " + bytes(64))
    body = "Opening remarks.\n\nThe lighthouse keeper spoke.\n\nClosing words."
    second = body.index("The lighthouse")
    second_end = body.index("\n\nClosing") - 1
    third = body.index("Closing")
    paragraphs = [(0, second - 3), (second, second_end), (third, len(body) - 1)]
    milliseconds = [(0, 4999), (5000, 9999), (10000, 14999)]
    sources = [
        cite(
            audio,
            range={"unit": "ms", "start": ms[0], "end": ms[1]},
            at={"start": p[0], "end": p[1]},
        )
        for p, ms in zip(paragraphs, milliseconds, strict=True)
    ]
    transcript = applied(write(client, "notes/talk.md", body, claim(*sources, kind="transcript")))
    applied(write(client, "notes/plain.md", "a lighthouse in plain words"))

    hits = search(client, "lighthouse", mode=mode)["hits"]
    on_transcript = [hit for hit in hits if hit["item_id"] == transcript["item_id"]]
    assert len(on_transcript) == 1, hits
    hit = on_transcript[0]
    assert (hit["version"], hit["path"]) == (transcript["version"], "notes/talk.md")
    assert hit["range"]["start"] <= second <= hit["range"]["end"]
    assert hit["derived_from"] == {
        "total": 1,
        "sources": [
            {
                "item_id": audio["item_id"],
                "version": 1,
                "range": {"unit": "ms", "start": 5000, "end": 9999},
                "state": "current",
            }
        ],
    }
    plain = [hit for hit in hits if hit["path"] == "notes/plain.md"]
    assert plain and "derived_from" not in plain[0]


@pytest.mark.parametrize("mode", ["keyword", "literal"])
def test_search_filters_by_origin_and_counts_the_same_filter(client, mode):
    """C9: totals per origin add up in both modes; a plain overwrite moves a text to original."""
    source = applied(write(client, "notes/source.md", "source"))
    for n in range(3):
        applied(write(client, f"notes/o{n}.md", f"harbor note {n}"))
    for n in range(2):
        applied(write(client, f"notes/d{n}.md", f"harbor summary {n}", claim(cite(source))))

    def totals() -> list[int]:
        return [
            search(client, "harbor", mode=mode, **({"origin": origin} if origin else {}))["total"]
            for origin in (None, "original", "derived")
        ]

    assert totals() == [5, 3, 2]
    derived = search(client, "harbor", mode=mode, origin="derived")["hits"]
    assert sorted(hit["path"] for hit in derived) == ["notes/d0.md", "notes/d1.md"]
    assert all("derived_from" in hit for hit in derived)
    first_page = search(client, "harbor", mode=mode, origin="original", limit=1)
    assert (len(first_page["hits"]), first_page["total"]) == (1, 3)

    applied(write(client, "notes/d0.md", "harbor summary, rewritten plainly"))
    assert totals() == [5, 4, 1]


@pytest.mark.data_files
def test_the_third_runs_index_is_rebuilt_under_the_new_passage_rule(tmp_path):
    """C10 (index part): the third run's directory starts, its index is rebuilt, search works."""
    data = tmp_path / "data"
    shutil.copytree(THIRD_RUN / "data", data)
    meta = data / "tenant-a" / "index" / "keyword" / "meta.json"
    assert "passages-v1" in json.loads(meta.read_text())["payload"]
    log_before = (data / "tenant-a" / "log.jsonl").read_bytes()
    server = start(data)
    try:
        client = Mcp(server.address)
        result = search(client, "harbor")
        assert result["coverage"]["readiness"] == "ready"
        assert result["total"] >= 1
        assert all(hit.get("derived_from") is None for hit in result["hits"])
        listed = client.call("item_list", {"prefix": ""})["items"]
        assert listed and {item["origin"] for item in listed} == {"original"}
    finally:
        server.stop()
    # Rebuilt under the passage rule now in force (domains came at v3, the
    # written position of a passage at v4).
    assert "passages-v4" in json.loads(meta.read_text())["payload"]
    assert (data / "tenant-a" / "log.jsonl").read_bytes() == log_before
