"""End-to-end tests for the edit line: how a text's versions are kept.

These drive the real daemon over streamable HTTP. A test whose docstring
starts with a promise's number is one of the cases that promise is judged
by.
"""

from __future__ import annotations

import json
import pathlib

import pytest
from support import Daemon, Mcp, build_binary, split_log_line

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
