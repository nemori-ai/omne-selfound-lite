"""End-to-end: an erasure leaves nothing of the item in any copy.

C8 and C12 on a real daemon over real files. A text with three versions, a
move and a derived text citing it, a node with a text field, and two media
items sharing one run of bytes are each erased. Afterwards every read of the
erased column of the read table answers by its own name; a byte scan of the
data root finds neither the body nor the path; the keyword index answers
nothing for it; `describe` reports every copy done; a restart changes none of
it; and the bytes the other item cites still read.

A scan that wants to find nothing first shows, in the same scenario, that it
finds the same string in a copy before the erasure: the file copy holds the
text under its path, and the index holds its words.
"""

from __future__ import annotations

import os
import pathlib
import subprocess

import pytest
from support import BINARY, COMPOSITION, TOOLS, Mcp, build_binary, composition_env
from test_identity_line import HomeDaemon
from test_media_line import digest_of, put_bytes

# Strings that appear nowhere else; each is what one byte scan looks for.
BODY = "The east wall is load bearing. Erase-line needle 7c1f."
PATH = "sealed/east-wall.md"
NODE_FIELD = "erase-line node needle 91aa"
TITLE = "erase-line title 4b2d"

TASK = {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}


def spellings(needle: bytes) -> dict[str, bytes]:
    """The ways a copy may keep `needle`: as its bytes; as lowercase hex,
    which is how the file backend's checkpoint keeps keys and values; and
    reversed, which is how a finite-state term dictionary may lay out a run
    of single transitions."""
    return {"bytes": needle, "hex": needle.hex().encode(), "reversed": needle[::-1]}


def scan(root: pathlib.Path, needles: list[bytes]) -> dict[bytes, list[str]]:
    """For each needle, where under `root` it was found, as
    `<path> (<spelling>)`; a needle found nowhere maps to an empty list."""
    hits: dict[bytes, list[str]] = {needle: [] for needle in needles}
    for path in sorted(root.rglob("*")):
        if not path.is_file() or path.is_symlink():
            continue
        try:
            data = path.read_bytes()
        except OSError:
            continue
        for needle in needles:
            for spelling, form in spellings(needle).items():
                if form in data:
                    hits[needle].append(f"{path} ({spelling})")
    return hits


class EraseDaemon(HomeDaemon):
    """A daemon started from a home directory on the composition under test."""

    def __init__(self, home: pathlib.Path):
        build_binary()
        home.mkdir(parents=True, exist_ok=True)
        self.env = {
            "PATH": os.environ["PATH"],
            "ENGRAM_HOME": str(home),
            "ENGRAM_BIND": "127.0.0.1:0",
            **composition_env(home / "data", COMPOSITION),
        }
        self.process = subprocess.Popen(
            [str(BINARY)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=self.env
        )
        stdout = self.process.stdout
        assert stdout is not None
        line = stdout.readline().strip()
        assert line.startswith("LISTENING "), line
        self.address = line.split(" ", 1)[1]


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def declare_on_request(client: Mcp) -> None:
    """A domain that promises to erase on request: the only kind erasure is
    declared for."""
    proposed = client.call(
        "model_change",
        {
            "types": [TASK],
            "policy": {"rules": [{"layer": "domain", "retention": {"kind": "on_request"}}]},
        },
    )
    assert proposed["outcome"] == "proposed", proposed
    client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


@pytest.fixture()
def daemon(home):
    server = EraseDaemon(home)
    yield server
    if server.process.poll() is None:
        server.stop()


@pytest.fixture()
def owner(daemon):
    client = Mcp(daemon.address, daemon.run("token").stdout.strip())
    declare_on_request(client)
    return client


def restart(home: pathlib.Path) -> tuple[EraseDaemon, Mcp]:
    again = EraseDaemon(home)
    return again, Mcp(again.address, again.run("token").stdout.strip())


def test_a_text_with_versions_a_move_and_a_citation_is_erased_everywhere(daemon, owner, home):
    """C8: every read of the erased column answers by name, and every copy
    that held the text no longer does."""
    first = applied(owner.call("text_write", {"path": "sealed/draft.md", "body": "first body"}))
    applied(owner.call("text_append", {"path": "sealed/draft.md", "addition": " and more"}))
    applied(owner.call("text_write", {"path": "sealed/draft.md", "body": BODY}))
    applied(owner.call("item_move", {"from": "sealed/draft.md", "to": PATH}))
    applied(
        owner.call(
            "text_write",
            {
                "path": "notes/summary.md",
                "body": "The wall carries the roof.",
                "derived_from": {
                    "kind": "summary",
                    "processor": "agent-a",
                    "sources": [{"item_id": first["item_id"], "version": 1}],
                },
            },
        )
    )

    # Before the erasure the same scan finds the text where a copy keeps it.
    needles = [BODY.encode(), PATH.encode()]
    if COMPOSITION == "file":
        copied = home / "data" / "default" / "files" / PATH
        assert copied.read_text(encoding="utf-8") == BODY
    before = scan(home / "data", needles)
    assert before[BODY.encode()], "the scan finds the body in no copy at all"

    erased = owner.call("item_erase", {"path": PATH})
    receipt = applied(erased)
    assert receipt["item_id"] == first["item_id"]

    # The path is free again: a read by path answers that nothing is there.
    by_path = owner.call("text_read", {"path": PATH})
    assert (by_path["outcome"], by_path["path"]) == ("not_found", PATH), by_path
    for tool, arguments in (
        ("text_read", {"item_id": first["item_id"]}),
        ("item_history", {"item_id": first["item_id"]}),
        (
            "item_locate",
            {"item_id": first["item_id"], "version": 1, "range": {"start": 0, "end": 3}},
        ),
    ):
        is_error, answer = owner.call_raw(tool, arguments)
        assert is_error and answer["code"] == "erased", (tool, answer)

    listed = owner.call("item_list", {"prefix": "sealed/"})
    assert listed["items"] == [], listed
    found = owner.call("search", {"query": "bearing"})
    assert found["hits"] == [], found

    # The derived text stays, and says its ground is gone without naming the
    # path of what was erased.
    rows = owner.call("item_lineage", {"direction": "sources", "path": "notes/summary.md"})
    assert rows["outcome"] == "served", rows
    [source] = rows["sources"]
    assert source["item_id"] == first["item_id"]
    assert source["state"] == "lost_grounding"
    assert "path" not in source

    described = owner.call("describe", {})
    erasure = described["erasure"]
    assert erasure["last"] == receipt["position"]
    roles = {copy["role"] for copy in erasure["copies"]}
    assert {"state", "sideband", "content"} <= roles, roles
    if COMPOSITION == "file":
        assert "mirror" in roles
    assert all(copy["done"] for copy in erasure["copies"]), erasure

    # A restart folds the log again and changes none of it.
    daemon.stop()
    again, client = restart(home)
    try:
        after = scan(home / "data", needles)
        assert after == {needle: [] for needle in needles}, after
        is_error, answer = client.call_raw("text_read", {"item_id": first["item_id"]})
        assert is_error and answer["code"] == "erased", answer
    finally:
        again.stop()


def test_a_node_with_a_text_field_is_erased_everywhere(daemon, owner, home):
    """C8: a node's field values are in the log and the state, nowhere else,
    and no copy keeps them once it is erased."""
    # The type may already stand from the policy declaration.
    assert owner.call("type_define", TASK)["outcome"] in {"applied", "unchanged"}
    written = applied(
        owner.call(
            "graph_write",
            {
                "nodes": [
                    {
                        "type": "task",
                        "key": "wall",
                        "fields": [{"name": "title", "type": "text", "value": NODE_FIELD}],
                    }
                ]
            },
        )
    )
    node = written["nodes"][0]
    daemon.stop()
    again, client = restart(home)
    try:
        # After a restart the state is written down; the same scan used
        # below finds the field there now.
        before = scan(home / "data", [NODE_FIELD.encode()])
        assert before[NODE_FIELD.encode()], "the scan finds the field in no copy at all"
        applied(client.call("item_erase", {"item_id": node["item_id"]}))
        is_error, answer = client.call_raw("node_read", {"node": {"id": node["item_id"]}})
        assert is_error and answer["code"] == "erased", answer
        by_key = client.call("node_read", {"node": {"type": "task", "key": "wall"}})
        assert by_key["outcome"] == "not_found", by_key
        listed = client.call("node_list", {"type": "task"})
        assert (listed["outcome"], listed["total"], listed["nodes"]) == ("served", 0, []), listed
        counts = {entry["name"]: entry["count"] for entry in client.call("type_list", {})["types"]}
        assert counts["task"] == 0, counts
    finally:
        again.stop()
    final = scan(home / "data", [NODE_FIELD.encode()])
    assert final == {NODE_FIELD.encode(): []}, final


def test_bytes_another_item_still_cites_survive_the_erasure(daemon, owner):
    """C8: a run of bytes one erased item and one living item both cite is
    left alone, and the living item reads it."""
    data = b"shared original bytes 5f3e"
    digest = digest_of(data)
    put_bytes(daemon, data, daemon.run("token").stdout.strip())
    applied(
        owner.call(
            "media_write",
            {
                "path": "media/keep.bin",
                "media_type": "application/octet-stream",
                "size": len(data),
                "digest": digest,
            },
        )
    )
    gone = applied(
        owner.call(
            "media_write",
            {
                "path": "media/gone.bin",
                "media_type": "application/octet-stream",
                "size": len(data),
                "digest": digest,
                "title": TITLE,
            },
        )
    )
    applied(owner.call("item_erase", {"item_id": gone["item_id"]}))

    stat = owner.call("media_stat", {"path": "media/keep.bin"})
    assert (stat["outcome"], stat["item"]["digest"]) == ("served", digest)
    read = owner.call("media_read", {"path": "media/keep.bin", "start": 0, "end": 4})
    assert (read["outcome"], read["start"], read["end"]) == ("served", 0, 4)
    is_error, answer = owner.call_raw("media_stat", {"item_id": gone["item_id"]})
    assert is_error and answer["code"] == "erased", answer


def test_the_face_lists_the_erasure_tool_and_the_instructions_name_it(daemon, owner):
    """C12: one more tool, named by the session instructions, still within
    the two kilobytes."""
    names = [tool["name"] for tool in owner.tools()]
    assert names == TOOLS
    assert "item_erase" in names
    instructions = owner.server["instructions"]
    assert len(instructions.encode()) <= 2048
    missing = [tool for tool in TOOLS if tool not in instructions]
    assert missing == [], missing
