"""End-to-end tests for the edit line: how a text's versions are kept.

These drive the real daemon over streamable HTTP. A test whose docstring
starts with a promise's number is one of the cases that promise is judged
by.
"""

from __future__ import annotations

import json
import pathlib
import shutil
import threading
import time

import pytest
from support import REPO, Daemon, Mcp, build_binary, split_log_line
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
        assert header["format"] == 4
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


# --- the change feed ------------------------------------------------------------------


def feed(client: Mcp, **asked) -> dict:
    page = client.call("changes", asked)
    assert page["outcome"] == "served", page
    return page


def every_change(client: Mcp, limit: int, **asked) -> list[dict]:
    """The whole feed, page by page at one page size, each page going on
    from where the one before ended."""
    found: list[dict] = []
    since = 0
    for _ in range(200):
        page = feed(client, since=since, limit=limit, **asked)
        assert all(change["position"] > since for change in page["changes"]), page
        found.extend(page["changes"])
        assert page["partial"] == (page["next"] < page["head"]), page
        if not page["partial"]:
            return found
        assert page["next"] > since, "a partial page that does not move on"
        since = page["next"]
    raise AssertionError("the feed does not end")


def test_the_change_feed_tells_every_kind_of_change_in_order_at_any_page_size(tmp_path):
    """C30: texts, media, nodes, edges and types all show up, once, in order.

    Each change says what it is about, how it changed, the address it had
    then, its version and who made it; a text says where it changed. The
    pages of any size, taken one after another, are the same feed: nothing
    is repeated and nothing is missed. Going on from a page's first position
    instead of its last, or splitting a write across two pages, turns this
    red.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        text = applied(client.call("text_write", {"path": "notes/a.md", "body": "one two three"}))
        applied(client.call("text_append", {"path": "notes/a.md", "addition": " four"}))
        applied(edit(client, text["item_id"], 2, [{"old_text": "two", "new_text": "2"}]))
        assert client.call("item_move", {"from": "notes/a.md", "to": "archive/a.md"})["outcome"]
        data = b"RIFF....WAVEfmt feed"
        put_bytes(server, data)
        media = {"media_type": "audio/wav", "size": len(data), "digest": digest_of(data)}
        clip = applied(client.call("media_write", {"path": "media/clip.wav", **media}))
        for declaration in (
            {"kind": "node", "name": "person"},
            {"kind": "node", "name": "component"},
            {"kind": "edge", "name": "owns", "from": ["person"], "to": ["component"]},
        ):
            assert client.call("type_define", declaration)["outcome"] == "applied"
        graph = client.call(
            "graph_write",
            {
                "nodes": [
                    {"type": "person", "key": "ada"},
                    {"type": "component", "key": "billing"},
                ],
                "edges": [
                    {
                        "type": "owns",
                        "from": {"type": "person", "key": "ada"},
                        "to": {"type": "component", "key": "billing"},
                    }
                ],
            },
        )
        ada, billing = graph["receipt"]["nodes"]
        (owns,) = graph["receipt"]["edges"]
        assert client.call("item_delete", {"item_id": owns["item_id"]})["outcome"] == "applied"
        assert client.call("item_delete", {"path": "media/clip.wav"})["outcome"] == "applied"

        whole = feed(client)
        changes = whole["changes"]
        assert (whole["head"], whole["next"], whole["partial"]) == (11, 11, False)
        assert [(c["position"], c["kind"], c["change"]) for c in changes] == [
            (1, "text", "created"),
            (2, "text", "appended"),
            (3, "text", "edited"),
            (4, "text", "moved"),
            (5, "media", "created"),
            (6, "type", "declared"),
            (7, "type", "declared"),
            (8, "type", "declared"),
            (9, "node", "created"),
            (9, "node", "created"),
            (9, "edge", "created"),
            (10, "edge", "deleted"),
            (11, "media", "deleted"),
        ]
        by_position = {c["position"]: c for c in changes}
        assert all(c["by"] == {"subject": "agent-a", "kind": "human"} for c in changes)
        assert all("body" not in c for c in changes)
        # A text: its item, its version, the path it had then, where it changed.
        assert [(c["version"], c["path"]) for c in changes[:4]] == [
            (1, "notes/a.md"),
            (2, "notes/a.md"),
            (3, "notes/a.md"),
            (4, "archive/a.md"),
        ]
        assert {c["item_id"] for c in changes[:4]} == {text["item_id"]}
        assert by_position[2]["ranges"] == [{"start": 13, "end": 17}]
        assert (by_position[3]["ranges"], by_position[3]["ranges_total"]) == (
            [{"start": 4, "end": 4}],
            1,
        )
        assert by_position[3]["intent"] == "tool:text_edit"
        assert (by_position[5]["item_id"], by_position[5]["path"]) == (
            clip["item_id"],
            "media/clip.wav",
        )
        # A declaration: the type. A node: its type and key. An edge: its
        # type and its two ends, also once it is deleted.
        assert [by_position[at]["type"] for at in (6, 7, 8)] == ["person", "component", "owns"]
        assert [(c["type"], c.get("key")) for c in changes[8:10]] == [
            ("person", "ada"),
            ("component", "billing"),
        ]
        for change in (changes[10], by_position[10]):
            assert (change["item_id"], change["type"]) == (owns["item_id"], "owns")
            assert (change["from"], change["to"]) == (ada["item_id"], billing["item_id"])

        for limit in (1, 2, 3, 5, 100):
            assert every_change(client, limit) == changes, f"page size {limit}"
        # A page does not split what one write changed.
        alone = feed(client, since=8, limit=1)
        assert (len(alone["changes"]), alone["next"]) == (3, 9)
        # A prefix keeps the items under it, and the position still moves on.
        notes = feed(client, prefix="notes/")
        assert [c["position"] for c in notes["changes"]] == [1, 2, 3]
        assert (notes["next"], notes["partial"]) == (11, False)
        assert every_change(client, 1, prefix="notes/") == notes["changes"]

        # The edges of a read.
        at_head = feed(client, since=11)
        assert (at_head["changes"], at_head["next"]) == ([], 11)
        limits = client.call("describe", {})["limits"]
        assert (limits["changes_limit"], limits["changes_wait_ms"]) == (100, 30000)
        for refused, code in (
            ({"since": 12}, "invalid_request"),
            ({"limit": limits["changes_limit"] + 1}, "limit_too_large"),
            ({"wait_ms": limits["changes_wait_ms"] + 1}, "limit_too_large"),
        ):
            is_error, payload = client.call_raw("changes", refused)
            assert is_error and payload["code"] == code, (refused, payload)
    finally:
        server.stop()


def test_a_read_that_waits_is_woken_by_a_commit_and_returns_empty_when_time_is_up(tmp_path):
    """C30: with a wait, no change means waiting until there is one or time is up.

    A read at the head that may wait returns as soon as another client
    commits, with that change, well before its time is up; twenty times in a
    row, so a wake-up lost between the read and the wait would show. With
    nothing committed it returns an empty page when its time is up, not
    before. A read that has changes to return does not wait at all.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        reader = Mcp(server.address)
        writer = Mcp(server.address)
        applied(writer.call("text_write", {"path": "a.md", "body": "start\n"}))
        for turn in range(20):
            head = feed(reader)["head"]
            heard: dict = {}

            def wait_for_one(since: int = head, into: dict = heard) -> None:
                began = time.monotonic()
                into["page"] = feed(Mcp(server.address), since=since, wait_ms=8000)
                into["took"] = time.monotonic() - began

            waiting = threading.Thread(target=wait_for_one)
            waiting.start()
            # Sometimes the commit lands before the reader has begun to wait,
            # sometimes after: both must be heard.
            time.sleep(0.0 if turn % 2 else 0.15)
            applied(writer.call("text_append", {"path": "a.md", "addition": f"line {turn}\n"}))
            waiting.join(timeout=20)
            assert not waiting.is_alive(), f"turn {turn}: the read never returned"
            page = heard["page"]
            assert [c["position"] for c in page["changes"]] == [head + 1], (turn, page)
            assert heard["took"] < 4.0, f"turn {turn}: woken after {heard['took']:.2f}s"

        began = time.monotonic()
        quiet = feed(reader, since=feed(reader)["head"], wait_ms=700)
        took = time.monotonic() - began
        assert quiet["changes"] == [] and 0.6 <= took < 3.0, (quiet, took)
        began = time.monotonic()
        assert len(feed(reader, since=0, wait_ms=8000)["changes"]) == 21
        assert time.monotonic() - began < 2.0, "a read with changes to return waited"
    finally:
        server.stop()


# --- where a range is now -------------------------------------------------------------


def locate(client: Mcp, item_id: str, version: int, where: dict, **more) -> dict:
    found = client.call(
        "item_locate", {"item_id": item_id, "version": version, "range": where, **more}
    )
    assert found["outcome"] == "served", found
    return found


def test_a_range_is_located_in_a_later_version_with_one_of_four_answers(tmp_path):
    """C31: at, changed, unchecked and deleted each hold.

    A range nothing touched is found where the changes around it left it,
    and reading that range gives the bytes it held. A range a version
    changed has no place and names the first version that changed it. More
    versions between than one call checks: how far it got, and where the
    range is there, to go on from. A deleted item: deleted, and the range
    still reads at the version it was read in.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        first = "alpha beta gamma delta"
        item_id = applied(client.call("text_write", {"path": "a.md", "body": first}))["item_id"]
        applied(edit(client, item_id, 1, [{"before": 0, "new_text": "# title\n"}]))
        applied(edit(client, item_id, 2, [{"old_text": "gamma", "new_text": "GAMMA!"}]))
        applied(client.call("text_append", {"path": "a.md", "addition": "\nmore"}))

        now: dict[str, dict] = {}
        for part in ("alpha", "beta", "delta"):
            found = locate(client, item_id, 1, closed_range(first, part))
            assert (found["state"], found["version"]) == ("at", 4), found
            assert read_place(client, item_id, 4, found["range"]) == part
            now[part] = found["range"]
        changed = locate(client, item_id, 1, closed_range(first, "beta gamma"))
        assert (changed["state"], changed["by_version"]) == ("changed", 3)
        assert "range" not in changed and "version" not in changed
        earlier = locate(client, item_id, 1, closed_range(first, "gamma"), to_version=2)
        assert (earlier["state"], earlier["version"]) == ("at", 2)
        assert read_place(client, item_id, 2, earlier["range"]) == "gamma"

        bound = client.call("describe", {})["limits"]["locate_versions"]
        for _ in range(bound + 1):
            applied(client.call("text_append", {"path": "a.md", "addition": "."}))
        far = locate(client, item_id, 4, now["alpha"])
        assert (far["state"], far["through_version"]) == ("unchecked", 4 + bound), far
        assert read_place(client, item_id, far["through_version"], far["range"]) == "alpha"
        onward = locate(client, item_id, far["through_version"], far["range"])
        assert (onward["state"], onward["version"]) == ("at", 5 + bound)

        for refused, code in (
            ({"range": {"start": 0, "end": 999}}, "range_invalid"),
            ({"range": {"start": 0, "end": 4}, "version": 3, "to_version": 2}, "invalid_request"),
        ):
            arguments = {"item_id": item_id, "version": 1, **refused}
            is_error, payload = client.call_raw("item_locate", arguments)
            assert is_error and payload["code"] == code, (refused, payload)
        missing = client.call(
            "item_locate",
            {"item_id": "no-such-item", "version": 1, "range": {"start": 0, "end": 0}},
        )
        assert missing["outcome"] == "not_found"

        assert client.call("item_delete", {"path": "a.md"})["outcome"] == "applied"
        gone = locate(client, item_id, 1, closed_range(first, "alpha"))
        assert gone["state"] == "deleted" and "range" not in gone
        assert read_place(client, item_id, 1, closed_range(first, "alpha")) == "alpha"
    finally:
        server.stop()


def test_a_citation_of_a_range_stays_current_until_its_range_is_changed(tmp_path):
    """C31: a change outside a cited range leaves the citation current.

    A derived text cites a range of a source. The source is edited
    elsewhere: the citation is still current and says where the range is
    now, and those bytes are the bytes that were cited. The range itself is
    edited: stale. A citation of the whole version is stale at the first
    edit, as before.
    """
    build_binary()
    server = Daemon(tmp_path, INDEX_OFF)
    try:
        client = Mcp(server.address)
        body = "The harbor opens at dawn. The bell rings at noon.\n"
        source = applied(client.call("text_write", {"path": "notes/source.md", "body": body}))
        quoted = "The bell rings at noon."
        cited = closed_range(body, quoted)

        def derive(path: str, range_of_source: dict | None) -> None:
            citation = {"item_id": source["item_id"], "version": 1}
            if range_of_source is not None:
                citation["range"] = {"unit": "bytes", **range_of_source}
            claim = {"kind": "summary", "processor": "agent-a", "sources": [citation]}
            applied(
                client.call("text_write", {"path": path, "body": "noted", "derived_from": claim})
            )

        def row(path: str) -> dict:
            listed = client.call("item_lineage", {"direction": "sources", "path": path})
            assert listed["outcome"] == "served", listed
            (only,) = listed["sources"]
            return only

        derive("d/bell.md", cited)
        derive("d/whole.md", None)
        assert (row("d/bell.md")["state"], row("d/bell.md")["range_now"]) == (
            "current",
            {"unit": "bytes", **cited},
        )

        applied(
            edit(client, source["item_id"], 1, [{"old_text": "at dawn", "new_text": "before dawn"}])
        )
        bell = row("d/bell.md")
        assert (bell["state"], bell["latest_version"]) == ("current", 2)
        assert bell["range"] == {"unit": "bytes", **cited}, "what was cited does not move"
        now = {key: bell["range_now"][key] for key in ("start", "end")}
        assert now["start"] == cited["start"] + len("before") - len("at")
        assert read_place(client, source["item_id"], 2, now) == quoted
        whole = row("d/whole.md")
        assert whole["state"] == "stale" and "range_now" not in whole

        applied(edit(client, source["item_id"], 2, [{"old_text": "noon", "new_text": "one"}]))
        bell = row("d/bell.md")
        assert bell["state"] == "stale" and "range_now" not in bell
    finally:
        server.stop()


@pytest.mark.data_files
def test_a_citation_recorded_by_an_earlier_program_is_judged_by_its_range(tmp_path):
    """C31: on a directory an earlier program wrote, the rule holds too.

    Its summary cites bytes of a note at one version; the note's next
    version added text after them. The citation is current, the row says
    where the range is now, and the bytes there are the bytes that were
    cited. The citation beside it names a whole version of a note that was
    written again: stale, as that program said. This is why nine of the
    answers recorded on this directory are compared with
    `answers-since.json` and not with the recording.
    """
    build_binary()
    data = tmp_path / "data"
    shutil.copytree(REPO / "tests" / "e2e" / "fixtures" / "fifth-slice-data" / "data", data)
    server = Daemon(data)
    try:
        client = Mcp(server.address)
        listed = client.call("item_lineage", {"direction": "sources", "path": "derived/summary.md"})
        assert listed["outcome"] == "served", listed
        ranged, whole = listed["sources"][:2]
        assert (ranged["state"], ranged["range"]["unit"]) == ("current", "bytes")
        cited = read_place(
            client,
            ranged["item_id"],
            ranged["version"],
            {key: ranged["range"][key] for key in ("start", "end")},
        )
        now = read_place(
            client,
            ranged["item_id"],
            ranged["latest_version"],
            {key: ranged["range_now"][key] for key in ("start", "end")},
        )
        assert cited == now == "Alpha note about the harbor, revised."
        assert ranged["latest_version"] > ranged["version"], "the source was written again"
        assert (whole["state"], "range" in whole, "range_now" in whole) == ("stale", False, False)
    finally:
        server.stop()
