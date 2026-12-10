"""End-to-end tests for the edit line: how a text's versions are kept.

These drive the real daemon over streamable HTTP. A test whose docstring
starts with a promise's number is one of the cases that promise is judged
by.
"""

from __future__ import annotations

import json
import pathlib
import threading
import time

import pytest
from support import Daemon, Mcp, build_binary, split_log_line
from test_media_line import digest_of, put_bytes

INDEX_OFF = {"ENGRAM_KEYWORD_INDEX": "off"}
LINE = "the quick brown fox jumps over the lazy dog, again and again.\n"


def big_text() -> str:
    """A text of exactly 100 KB."""
    return (LINE * (100_000 // len(LINE) + 1))[:100_000]


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def version_of(client: Mcp, item_id: str, version: int) -> str:
    read = client.call("text_read", {"item_id": item_id, "version": version})
    assert read["outcome"] == "served", read
    return read["item"]["body"]


def log_of(root: pathlib.Path) -> pathlib.Path:
    return root / "tenant-a" / "log.jsonl"


@pytest.mark.data_files
def test_a_small_change_to_a_large_text_grows_the_log_by_a_small_record(tmp_path):
    """C29: a 40-byte change to a 100 KB text grows the log by under 1 KiB.

    The first write keeps the text whole; the change is kept as the part it
    added, in a line of format 3, and the text still reads back whole. A
    program that kept every version whole would grow the log by the size of
    the text, and turns this red.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        body = big_text()
        item = applied(client.call("text_write", {"path": "docs/big.md", "body": body}))
        log = log_of(tmp_path)
        before = log.stat().st_size
        assert before > 100_000, "the first version is kept whole"

        addition = "x" * 39 + "\n"
        applied(client.call("text_append", {"path": "docs/big.md", "addition": addition}))
        growth = log.stat().st_size - before
        assert growth <= 1024, f"a 40-byte change grew the log by {growth} bytes"

        header, text = split_log_line(log.read_text().splitlines()[-1])
        assert header["format"] == 3
        assert '"kind":"text_patch"' in text
        assert version_of(client, item["item_id"], 2) == body + addition
        assert version_of(client, item["item_id"], 1) == body
    finally:
        server.stop()


def test_every_version_of_a_text_changed_two_hundred_times_reads_back(tmp_path):
    """C29: after 200 changes each version reads back as it was then.

    A 100 KB text takes 200 changes of 40 bytes. Every version, read by
    item id and version, is the text as it stood then, and a process started
    on the same data reads the same. Laying a patch on the wrong version, or
    losing one, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        client.timeout = 30.0
        bodies = [big_text()]
        item = applied(client.call("text_write", {"path": "docs/big.md", "body": bodies[0]}))
        for change in range(200):
            addition = f"change {change:>4}: {'.' * 26}\n"
            assert len(addition) == 40
            receipt = applied(
                client.call("text_append", {"path": "docs/big.md", "addition": addition})
            )
            assert receipt["version"] == change + 2
            bodies.append(bodies[-1] + addition)
        item_id = item["item_id"]
        for version, body in enumerate(bodies, start=1):
            assert version_of(client, item_id, version) == body, f"version {version}"
    finally:
        server.stop()

    again = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(again.address)
        client.timeout = 30.0
        for version in (1, 2, 64, 65, 66, 129, 200, 201):
            assert version_of(client, item_id, version) == bodies[version - 1], (
                f"version {version} after a restart"
            )
    finally:
        again.stop()


def test_a_text_kept_as_its_changes_is_searched_whole(tmp_path):
    """C29: the keyword index reads a version kept as a patch back whole.

    A word that only an appended part holds is found, at a range of the
    whole text that reads back as the passage, and a word of the part before
    it is still found in the same version.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        first = "The harbor log opens with the keeper's name.\n\n"
        item = applied(client.call("text_write", {"path": "notes/log.md", "body": first}))
        addition = "A zanzibar clipper anchored at dusk.\n"
        applied(client.call("text_append", {"path": "notes/log.md", "addition": addition}))
        for word in ("zanzibar", "keeper"):
            found = client.call("search", {"query": word})
            assert found["outcome"] == "served", found
            [hit] = found["hits"]
            assert (hit["item_id"], hit["version"]) == (item["item_id"], 2), hit
            passage = client.call(
                "text_read",
                {"item_id": hit["item_id"], "version": hit["version"], **hit["range"]},
            )
            assert word in passage["item"]["body"], passage
    finally:
        server.stop()


@pytest.mark.data_files
def test_the_file_copy_of_a_text_kept_as_its_changes_is_the_whole_text(tmp_path):
    """C29: the copy a person can open holds the whole text after a patch.

    The file follows an append and a move that the log keeps as patches.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        applied(client.call("text_write", {"path": "notes/a.md", "body": "first line\n"}))
        applied(client.call("text_append", {"path": "notes/a.md", "addition": "second line\n"}))
        files = tmp_path / "tenant-a" / "files"
        assert (files / "notes/a.md").read_text() == "first line\nsecond line\n"
        moved = client.call("item_move", {"from": "notes/a.md", "to": "notes/b.md"})
        assert moved["outcome"] == "applied", moved
        assert (files / "notes/b.md").read_text() == "first line\nsecond line\n"
        assert not (files / "notes/a.md").exists()
    finally:
        server.stop()


@pytest.mark.data_files
def test_a_text_is_kept_whole_as_often_as_the_service_declares(tmp_path):
    """C29: the bound on a version's records is declared, and is the one in force.

    `describe` reports how many records a read of one version may take. In
    the log, the versions kept whole are that many apart, so no version
    stands further from its keyframe than declared. A service that kept
    patches without end, or declared another number, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        limits = client.call("describe", {})["limits"]
        assert (limits["version_records"], limits["edit_window"]) == (64, 256)
        body = LINE * 160
        item = applied(client.call("text_write", {"path": "notes/log.md", "body": body}))
        for change in range(130):
            addition = f"entry {change:>4}: {'.' * 27}\n"
            applied(client.call("text_append", {"path": "notes/log.md", "addition": addition}))
        whole = []
        for line in log_of(tmp_path).read_text().splitlines():
            _, text = split_log_line(line)
            [effect] = json.loads(text)["effects"]
            assert effect["item_id"] == item["item_id"]
            if effect["value"]["kind"] == "text":
                whole.append(effect["version"])
        every = limits["version_records"]
        assert whole == [1, 1 + every, 1 + 2 * every], whole
    finally:
        server.stop()


# --- text_edit: three ways of naming a part -------------------------------------------

PLAN = "# Plan\n\nStatus: pending.\n\nNotes: none yet.\n"


def edit(client: Mcp, item_id: str, based_on: int, edits: list[dict], **extra) -> dict:
    return client.call(
        "text_edit", {"item_id": item_id, "based_on": based_on, "edits": edits, **extra}
    )


def rejected(result: dict) -> dict:
    """The one violation of a rejected write."""
    assert result["outcome"] == "rejected", result
    [violation] = result["violations"]
    return violation


def body_of(client: Mcp, path: str) -> str:
    return client.call("text_read", {"path": path})["item"]["body"]


def closed_range(body: str, part: str) -> dict:
    """The byte-closed range of the one place `part` occurs in `body`."""
    assert body.count(part) == 1, part
    start = len(body[: body.index(part)].encode())
    return {"start": start, "end": start + len(part.encode()) - 1}


def read_place(client: Mcp, item_id: str, version: int, place: dict) -> str:
    read = client.call("text_read", {"item_id": item_id, "version": version, **place})
    assert read["outcome"] == "served", read
    return read["item"]["body"]


def test_an_edit_names_what_it_replaces_in_three_ways(tmp_path):
    """C27: old text, a byte range and an insert point each change their part.

    One call carries all three; they are applied together, the rest of the
    text stands, and the receipt says where each edit's text is in the new
    version, in the order asked: reading those ranges gives the texts. A
    removal has a point, not a range. An edit whose text is already there
    is unchanged and makes no version.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        item = applied(client.call("text_write", {"path": "notes/plan.md", "body": PLAN}))
        item_id = item["item_id"]
        asked = [
            {"old_text": "Status: pending.", "new_text": "Status: approved."},
            {"range": closed_range(PLAN, "none yet"), "new_text": "two, see below"},
            {"before": 0, "new_text": "<!-- reviewed -->\n"},
        ]
        result = edit(client, item_id, 1, asked)
        receipt = applied(result)
        assert (receipt["item_id"], receipt["version"]) == (item_id, 2)
        expected = "<!-- reviewed -->\n# Plan\n\nStatus: approved.\n\nNotes: two, see below.\n"
        assert body_of(client, "notes/plan.md") == expected
        assert len(receipt["placed"]) == 3
        for one, place in zip(asked, receipt["placed"], strict=True):
            assert sorted(place) == ["end", "start"], place
            assert read_place(client, item_id, 2, place) == one["new_text"]

        removed = applied(
            edit(client, item_id, 2, [{"old_text": "<!-- reviewed -->\n", "new_text": ""}])
        )
        assert removed["placed"] == [{"before": 0}]
        assert body_of(client, "notes/plan.md") == expected.removeprefix("<!-- reviewed -->\n")

        again = edit(
            client,
            item_id,
            3,
            [
                {
                    "range": closed_range(body_of(client, "notes/plan.md"), "approved"),
                    "new_text": "approved",
                }
            ],
        )
        assert (again["outcome"], again["version"]) == ("unchanged", 3), again
        history = client.call("item_history", {"item_id": item_id})
        assert [entry["version"] for entry in history["entries"]] == [3, 2, 1]
    finally:
        server.stop()


@pytest.mark.data_files
def test_each_refusal_of_an_edit_has_its_name_and_leaves_no_trace(tmp_path):
    """C27: every row of the table that refuses, through the tool.

    Each refusal names its reason and carries what puts it right: which
    edit, which version, where the item is now. After all of them the item
    is at the version it had and the log file has not changed by a byte. A
    refusal that wrote first, or one that guessed at an ambiguous text,
    turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        text = "héllo one two two three\n"
        item_id = applied(client.call("text_write", {"path": "a.md", "body": text}))["item_id"]
        gone = applied(client.call("text_write", {"path": "gone.md", "body": "soon deleted"}))
        assert client.call("item_delete", {"path": "gone.md"})["outcome"] == "applied"
        data = b"RIFF....WAVEfmt edit"
        put_bytes(server, data)
        clip = applied(
            client.call(
                "media_write",
                {
                    "path": "clip.wav",
                    "media_type": "audio/wav",
                    "size": len(data),
                    "digest": digest_of(data),
                },
            )
        )
        limit = client.call("describe", {})["limits"]["text_body_bytes"]
        before = log_of(tmp_path).read_bytes()

        one = [{"old_text": "one", "new_text": "1"}]
        rows = [
            # (what, item, based_on, edits, code, details it must carry)
            ("no such item", "no-such-item", 1, one, "not_found", {}),
            ("media", clip["item_id"], 1, one, "wrong_kind", {}),
            ("deleted", gone["item_id"], 1, one, "not_found", {}),
            ("a version it never had", item_id, 2, one, "not_found", {}),
            (
                "text that is not there",
                item_id,
                1,
                [{"old_text": "four", "new_text": "4"}],
                "text_not_found",
                {"edit": "0"},
            ),
            (
                "text that is there twice",
                item_id,
                1,
                [one[0], {"old_text": "two", "new_text": "2"}],
                "text_ambiguous",
                {"edit": "1"},
            ),
            (
                "a range past the end",
                item_id,
                1,
                [{"range": {"start": 20, "end": 99}, "new_text": "x"}],
                "range_invalid",
                {},
            ),
            (
                "a range that splits a character",
                item_id,
                1,
                [{"range": {"start": 0, "end": 1}, "new_text": "x"}],
                "range_invalid",
                {},
            ),
            (
                "a point inside a character",
                item_id,
                1,
                [{"before": 2, "new_text": "x"}],
                "range_invalid",
                {},
            ),
            (
                "two edits of one part",
                item_id,
                1,
                [one[0], {"range": closed_range(text, "one two"), "new_text": "x"}],
                "range_invalid",
                {},
            ),
            (
                "two inserts at one point",
                item_id,
                1,
                [{"before": 6, "new_text": "a"}, {"before": 6, "new_text": "b"}],
                "range_invalid",
                {},
            ),
            (
                "a text over the limit",
                item_id,
                1,
                [{"before": 0, "new_text": "x" * limit}],
                "body_too_large",
                {},
            ),
        ]
        for what, item, based_on, edits, code, details in rows:
            violation = rejected(edit(client, item, based_on, edits))
            assert violation["code"] == code, (what, violation)
            for key, value in details.items():
                assert violation["details"][key] == value, (what, violation)
        # What the face itself refuses: an edit names its base and its place.
        for what, arguments in [
            ("no base version", {"item_id": item_id, "edits": one}),
            ("no edits", {"item_id": item_id, "based_on": 1, "edits": []}),
            ("a path in place of the item", {"path": "a.md", "based_on": 1, "edits": one}),
            (
                "two ways of naming one part",
                {
                    "item_id": item_id,
                    "based_on": 1,
                    "edits": [{"old_text": "one", "before": 0, "new_text": "1"}],
                },
            ),
        ]:
            is_error, payload = client.call_raw("text_edit", arguments)
            assert is_error and payload["code"] == "invalid_request", (what, payload)

        read = client.call("text_read", {"path": "a.md"})["item"]
        assert (read["version"], read["body"]) == (1, text)
        assert log_of(tmp_path).read_bytes() == before, "a refused edit left bytes in the log"
    finally:
        server.stop()


def test_an_edit_based_too_far_back_says_where_the_item_is_now(tmp_path):
    """C27: a base older than the declared window is base_too_old.

    The refusal carries the current version; the same edit written against
    a version inside the window lands.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        window = client.call("describe", {})["limits"]["edit_window"]
        item_id = applied(client.call("text_write", {"path": "a.md", "body": "one two\n"}))[
            "item_id"
        ]
        for _ in range(window + 1):
            applied(client.call("text_append", {"path": "a.md", "addition": ".\n"}))
        latest = window + 2
        one = [{"old_text": "one", "new_text": "1"}]
        violation = rejected(edit(client, item_id, 1, one))
        assert violation["code"] == "base_too_old", violation
        assert violation["details"]["current_version"] == str(latest)
        assert applied(edit(client, item_id, 2, one))["version"] == latest + 1
    finally:
        server.stop()


# --- several writers of one text ------------------------------------------------------


def test_edits_by_two_writers_to_different_parts_all_land_at_once(tmp_path):
    """C28: twelve edits by two writers, none of them retried.

    One writer puts a line at the head every few hundredths of a second;
    the other reads, waits as long, and adds a line at the end of what it
    read. Each writes against the version it last saw, which is seldom the
    current one. All twelve are applied at the first call and the text
    holds every line of both, each writer's in its own order. With whole
    writes against a base version, all but the first of each pair conflict.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        item_id = applied(
            client.call("text_write", {"path": "notes/shared.md", "body": "# Log\n\nmiddle\n"})
        )["item_id"]
        outcomes: dict[str, list[str]] = {"head": [], "tail": []}
        # For each edit: how many versions lay between the one it was written
        # against and the one it made.
        behind: list[int] = []

        def head_writer() -> None:
            mine = Mcp(server.address)
            for turn in range(6):
                seen = mine.call("text_read", {"item_id": item_id})["item"]
                done = edit(
                    mine,
                    item_id,
                    seen["version"],
                    [{"before": 0, "new_text": f"head {turn}\n"}],
                )
                outcomes["head"].append(done["outcome"])
                behind.append(done["receipt"]["version"] - seen["version"] - 1)
                time.sleep(0.05)

        def tail_writer() -> None:
            mine = Mcp(server.address)
            for turn in range(6):
                seen = mine.call("text_read", {"item_id": item_id})["item"]
                time.sleep(0.05)
                done = edit(
                    mine,
                    item_id,
                    seen["version"],
                    [{"before": len(seen["body"].encode()), "new_text": f"tail {turn}\n"}],
                )
                outcomes["tail"].append(done["outcome"])
                behind.append(done["receipt"]["version"] - seen["version"] - 1)

        writers = [threading.Thread(target=head_writer), threading.Thread(target=tail_writer)]
        for writer in writers:
            writer.start()
        for writer in writers:
            writer.join(timeout=60)
        assert outcomes == {"head": ["applied"] * 6, "tail": ["applied"] * 6}, outcomes
        assert any(behind), "no edit was written against an older version: the writers never met"
        final = client.call("text_read", {"item_id": item_id})["item"]
        assert final["version"] == 13
        lines = final["body"].splitlines()
        assert [line for line in lines if line.startswith("head")] == [
            f"head {turn}" for turn in reversed(range(6))
        ]
        assert [line for line in lines if line.startswith("tail")] == [
            f"tail {turn}" for turn in range(6)
        ]
        assert "middle" in lines and lines.index("middle") < lines.index("tail 0")
    finally:
        server.stop()


def test_the_later_edit_of_one_part_is_a_conflict_that_names_the_version(tmp_path):
    """C28: two writers rewrite one sentence; the later is told who was first.

    The refusal says which of its edits met the change and which version
    made it. None of the call is applied, not even its edits of other
    parts. Written again against the current version, it lands.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        item_id = applied(client.call("text_write", {"path": "notes/plan.md", "body": PLAN}))[
            "item_id"
        ]
        first = [{"old_text": "Status: pending.", "new_text": "Status: approved."}]
        assert applied(edit(client, item_id, 1, first))["version"] == 2
        later = [
            {"old_text": "none yet", "new_text": "one"},
            {"old_text": "Status: pending.", "new_text": "Status: rejected."},
        ]
        violation = rejected(edit(client, item_id, 1, later))
        assert violation["code"] == "edit_conflict", violation
        assert violation["details"] == {"edit": "1", "by_version": "2"}
        read = client.call("text_read", {"item_id": item_id})["item"]
        assert (read["version"], "none yet" in read["body"]) == (2, True)

        later[1] = {"old_text": "Status: approved.", "new_text": "Status: rejected."}
        assert applied(edit(client, item_id, 2, later))["version"] == 3
        assert body_of(client, "notes/plan.md") == "# Plan\n\nStatus: rejected.\n\nNotes: one.\n"
    finally:
        server.stop()


# --- a write that names its item ------------------------------------------------------


def test_a_versioned_write_that_names_its_item_is_refused_over_a_new_item(tmp_path):
    """C32: an item deleted and another created at its path are told apart.

    A reader holds an item and its version. The item is deleted, and
    another is created at the path and written until it has the same
    version number. A whole write, a move and a delete that carry the
    reader's version and item are each refused, and the new item stands as
    it was. The same write without the item is accepted: the version alone
    cannot tell the two apart. Naming the item that is there is accepted.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        path = "notes/plan.md"

        def replaced(at: str) -> tuple[dict, dict]:
            applied(client.call("text_write", {"path": at, "body": "first item, v1"}))
            applied(client.call("text_write", {"path": at, "body": "first item, v2"}))
            held = client.call("text_read", {"path": at})["item"]
            assert client.call("item_delete", {"path": at})["outcome"] == "applied"
            applied(client.call("text_write", {"path": at, "body": "second item, v1"}))
            applied(client.call("text_write", {"path": at, "body": "someone else's document"}))
            now = client.call("text_read", {"path": at})["item"]
            assert now["version"] == held["version"] and now["item_id"] != held["item_id"]
            return held, now

        held, now = replaced(path)
        based = {"based_on": held["version"], "item_id": held["item_id"]}
        stale = [
            ("text_write", {"path": path, "body": "written by the stale reader", **based}),
            ("item_move", {"from": path, "to": "notes/elsewhere.md", **based}),
            ("item_delete", {"path": path, **based}),
        ]
        for tool, arguments in stale:
            violation = rejected(client.call(tool, arguments))
            assert violation["code"] == "version_conflict", (tool, violation)
            assert violation["details"]["item_id"] == now["item_id"], (tool, violation)
        after = client.call("text_read", {"path": path})["item"]
        assert after == now, "a refused write changed the new item"

        # Naming the item that is there changes nothing about the write.
        named = {"based_on": now["version"], "item_id": now["item_id"]}
        assert applied(client.call("text_write", {"path": path, "body": "mine", **named}))
        # A write that names its item does not create one.
        gone = applied(client.call("text_write", {"path": "notes/gone.md", "body": "x"}))
        assert client.call("item_delete", {"path": "notes/gone.md"})["outcome"] == "applied"
        violation = rejected(
            client.call(
                "text_write",
                {"path": "notes/gone.md", "body": "y", "based_on": 1, "item_id": gone["item_id"]},
            )
        )
        assert violation["code"] == "not_found", violation

        # Without the item, the version alone lets the stale write through.
        held, now = replaced("notes/other.md")
        blind = client.call(
            "text_write",
            {"path": "notes/other.md", "body": "over the wrong item", "based_on": held["version"]},
        )
        assert blind["outcome"] == "applied", blind
        assert blind["receipt"]["item_id"] == now["item_id"]
    finally:
        server.stop()


# --- provenance through an edit -------------------------------------------------------


def test_provenance_follows_the_text_it_covers_through_edits(tmp_path):
    """C27, C33: what a text was derived from moves with the text, and goes with it.

    An insert in front moves a record and its citation along. An edit that
    says where its own text came from adds a record over what it wrote, its
    citation placed where the text landed. Replacing the text a citation
    supports takes the citation away, and a record left with none goes with
    it. Keeping a record over text that is gone, or leaving one where the
    text used to be, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        source = applied(
            client.call("text_write", {"path": "notes/source.md", "body": "the harbor at dawn"})
        )
        cite = {"item_id": source["item_id"], "version": 1}
        body = "Summary: dawn at the harbor. More to come.\n"
        quoted = "dawn at the harbor"
        claim = {
            "kind": "summary",
            "processor": "agent-a",
            "sources": [{**cite, "at": closed_range(body, quoted)}],
        }
        item_id = applied(
            client.call(
                "text_write", {"path": "notes/derived.md", "body": body, "derived_from": claim}
            )
        )["item_id"]

        def rows() -> list[tuple]:
            listed = client.call("item_lineage", {"direction": "sources", "item_id": item_id})
            assert listed["outcome"] == "served", listed
            return [(row["kind"], row.get("span"), row.get("at")) for row in listed["sources"]]

        def through_the_end(text: str, start: int) -> dict:
            return {"start": start, "end": len(text.encode()) - 1}

        assert rows() == [("summary", through_the_end(body, 0), closed_range(body, quoted))]

        title = "# Harbor\n\n"
        applied(edit(client, item_id, 1, [{"before": 0, "new_text": title}]))
        now = title + body
        assert rows() == [("summary", through_the_end(now, len(title)), closed_range(now, quoted))]

        more = "The bell rang twice."
        second = applied(
            edit(
                client,
                item_id,
                2,
                [{"old_text": "More to come.", "new_text": more}],
                derived_from={
                    "kind": "transcript",
                    "processor": "agent-a",
                    "sources": [{**cite, "at": {"start": 4, "end": 7}}],
                },
            )
        )
        now = now.replace("More to come.", more)
        [place] = second["placed"]
        assert place == closed_range(now, more)
        assert rows() == [
            ("summary", through_the_end(now, len(title)), closed_range(now, quoted)),
            ("transcript", place, closed_range(now, "bell")),
        ]

        applied(edit(client, item_id, 3, [{"old_text": quoted, "new_text": "the tide table"}]))
        now = now.replace(quoted, "the tide table")
        assert rows() == [("transcript", closed_range(now, more), closed_range(now, "bell"))]
        read = client.call("text_read", {"item_id": item_id})
        assert (read["item"]["body"], read["origin"], read["sources_total"]) == (now, "derived", 1)
    finally:
        server.stop()
