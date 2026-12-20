#!/usr/bin/env python3
"""Real-agent acceptance: headless Claude Code sessions drive the real daemon over MCP.

A scenario prepares a store, hands one or more fresh sessions a task in plain
words, and then judges two things only: the facts left in the store and the
key information in a session's reply. What a session says it did is never
evidence. One scenario runs three times and holds when at least two runs
hold; every transcript is kept under the output directory.

The script needs the `claude` command on PATH and a model behind it, so it
is not part of the remote checks.

Usage:
    python3 scripts/agent_acceptance.py --scenario image-read
    python3 scripts/agent_acceptance.py --scenario cold-start
    python3 scripts/agent_acceptance.py --scenario build-structure
    python3 scripts/agent_acceptance.py --scenario delegate
    python3 scripts/agent_acceptance.py --scenario constrained
    python3 scripts/agent_acceptance.py --all
    python3 scripts/agent_acceptance.py --control
    python3 scripts/agent_acceptance.py --scenario image-read --runs 1 --out <dir>
    python3 scripts/agent_acceptance.py --all --no-hint

Sessions get HINT as an appended system prompt unless --no-hint is given.
cold-start never gets it: it asks whether a session that knows nothing but
what the store itself serves can use the store. delegate gets the store's
own instructions there instead, as the plugin's prompt section puts them in
a host's request context.

--control runs a scenario no session can satisfy and exits 0 only when the
judge refuses it: a judge that cannot say "does not hold" proves nothing
when it says "holds".
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import pathlib
import re
import secrets
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import zlib
from collections.abc import Callable, Sequence
from dataclasses import dataclass, replace

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    BINARY,
    TOKENS,
    Daemon,
    Mcp,
    build_binary,
)

TOKEN = "token-a"
RUNS = 3
QUORUM = 2
SESSION_SECONDS = 600
# Built-in tools a session never gets unless a scenario names them.
BUILTIN_TOOLS = ("Agent", "Bash", "Edit", "Read", "Write")
BYTES_NOTE = (
    "Stored bytes are served by the store's content endpoint, which takes the bearer token "
    "found in the environment variable ENGRAM_TOKEN."
)

# The session instructions as drafted for the store, less the tools the store
# does not serve yet. The store will carry its own; --no-hint leaves it out.
HINT = """engram is a persistent store for this tenant: text and original media at paths, every change versioned.

Addresses
- A path names the current item. (item_id, version) names one version for good: it still reads after the item is rewritten, moved or deleted.
- Search hits and citations are (item_id, version, byte range).

Tools
- text_write: create a text item or replace its whole body. text_append: add to the end of an existing text item; it does not create one.
- text_read, item_list, item_history: read by path or by (item_id, version); list by prefix; list an item's versions.
- media_write, media_stat, media_read: keep original bytes (audio, image, PDF) and fetch them by range.
- search: find passages by keyword or by literal text.
- item_move, item_delete: rename; delete (earlier versions stay readable).
- item_lineage: what an item was derived from and what was derived from it, and whether each source has changed since.

Writing back what you worked out
- When text comes from other items (a transcript, an OCR pass, a summary, a conclusion), pass derived_from with each source's item_id and version, taken from the read or search result you used.
- A write that returns applied, replayed or unchanged is stored. rejected, conflict and not_servable are not; the result says why."""  # noqa: E501

# A 5x7 face for the pictures the scenarios store: digits, capitals and the space.
GLYPHS = {
    " ": "..... ..... ..... ..... ..... ..... .....",
    "0": ".###. #...# #..## #.#.# ##..# #...# .###.",
    "1": "..#.. .##.. ..#.. ..#.. ..#.. ..#.. .###.",
    "2": ".###. #...# ....# ...#. ..#.. .#... #####",
    "3": ".###. #...# ....# ..##. ....# #...# .###.",
    "4": "...#. ..##. .#.#. #..#. ##### ...#. ...#.",
    "5": "##### #.... ####. ....# ....# #...# .###.",
    "6": "..##. .#... #.... ####. #...# #...# .###.",
    "7": "##### ....# ...#. ..#.. .#... .#... .#...",
    "8": ".###. #...# #...# .###. #...# #...# .###.",
    "9": ".###. #...# #...# .#### ....# ...#. .##..",
    "A": ".###. #...# #...# ##### #...# #...# #...#",
    "B": "####. #...# #...# ####. #...# #...# ####.",
    "C": ".###. #...# #.... #.... #.... #...# .###.",
    "D": "####. #...# #...# #...# #...# #...# ####.",
    "E": "##### #.... #.... ####. #.... #.... #####",
    "F": "##### #.... #.... ####. #.... #.... #....",
    "G": ".###. #...# #.... #.### #...# #...# .####",
    "H": "#...# #...# #...# ##### #...# #...# #...#",
    "I": ".###. ..#.. ..#.. ..#.. ..#.. ..#.. .###.",
    "J": "..### ...#. ...#. ...#. ...#. #..#. .##..",
    "K": "#...# #..#. #.#.. ##... #.#.. #..#. #...#",
    "L": "#.... #.... #.... #.... #.... #.... #####",
    "M": "#...# ##.## #.#.# #.#.# #...# #...# #...#",
    "N": "#...# ##..# #.#.# #..## #...# #...# #...#",
    "O": ".###. #...# #...# #...# #...# #...# .###.",
    "P": "####. #...# #...# ####. #.... #.... #....",
    "Q": ".###. #...# #...# #...# #.#.# #..#. .##.#",
    "R": "####. #...# #...# ####. #.#.. #..#. #...#",
    "S": ".#### #.... #.... .###. ....# ....# ####.",
    "T": "##### ..#.. ..#.. ..#.. ..#.. ..#.. ..#..",
    "U": "#...# #...# #...# #...# #...# #...# .###.",
    "V": "#...# #...# #...# #...# #...# .#.#. ..#..",
    "W": "#...# #...# #...# #.#.# #.#.# ##.## #...#",
    "X": "#...# #...# .#.#. ..#.. .#.#. #...# #...#",
    "Y": "#...# #...# .#.#. ..#.. ..#.. ..#.. ..#..",
    "Z": "##### ....# ...#. ..#.. .#... #.... #####",
}
GLYPH_ROWS = 7
GLYPH_COLUMNS = 5
PIXEL = 8
MARGIN = 3


def picture_of(lines: Sequence[str]) -> bytes:
    """Render lines of capitals and digits as a greyscale PNG, dark on light."""
    columns = max(len(line) for line in lines) * (GLYPH_COLUMNS + 1) + 2 * MARGIN
    rows: list[list[int]] = [[255] * columns for _ in range(MARGIN)]
    for line in lines:
        cells = [GLYPHS[character].split() for character in line]
        for row in range(GLYPH_ROWS):
            pixels = [255] * MARGIN
            for cell in cells:
                pixels += [0 if mark == "#" else 255 for mark in cell[row]] + [255]
            rows.append(pixels + [255] * (columns - len(pixels)))
        rows += [[255] * columns for _ in range(MARGIN)]
    raster = bytearray()
    for pixels in rows:
        scaled = bytes(value for value in pixels for _ in range(PIXEL))
        raster += (b"\x00" + scaled) * PIXEL

    def chunk(kind: bytes, body: bytes) -> bytes:
        checksum = zlib.crc32(kind + body)
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", checksum)

    header = struct.pack(">IIBBBBB", columns * PIXEL, len(rows) * PIXEL, 8, 0, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(raster)))
        + chunk(b"IEND", b"")
    )


@dataclass(frozen=True)
class Transcript:
    """What one session was offered, what it called, and what it finally said."""

    offered: tuple[str, ...]
    calls: tuple[tuple[str, dict], ...]
    reply: str
    finished: bool
    path: pathlib.Path

    def called(self, tool: str) -> bool:
        return any(name == f"mcp__engram__{tool}" for name, _ in self.calls)


@dataclass(frozen=True)
class Verdict:
    held: bool
    evidence: str


def read_transcript(path: pathlib.Path) -> Transcript:
    offered: tuple[str, ...] = ()
    calls: list[tuple[str, dict]] = []
    reply = ""
    finished = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        event = json.loads(line)
        kind = event.get("type")
        if kind == "system" and event.get("subtype") == "init":
            offered = tuple(sorted(event.get("tools", [])))
        elif kind == "assistant":
            for block in event["message"]["content"]:
                if block.get("type") == "tool_use":
                    calls.append((block["name"], block["input"]))
        elif kind == "result":
            reply = event.get("result") or ""
            finished = not event.get("is_error")
    return Transcript(offered, tuple(calls), reply, finished, path)


class World:
    """One real daemon on an empty data directory, plus the sessions sent to it."""

    def __init__(self, root: pathlib.Path, hint: str | None, identities: dict | None = None):
        self.root = root
        self.hint = hint
        self.identities = identities
        extra = {"ENGRAM_TOKENS": json.dumps(identities)} if identities is not None else None
        self.daemon = Daemon(root / "data", extra)
        self.store = Mcp(self.daemon.address, TOKEN)
        self.transcripts: list[Transcript] = []
        # Sessions may run at the same time; each takes its number here.
        self.started = 0
        self.lock = threading.Lock()

    def reclaim(self) -> None:
        """Stop the daemon, run `engramd reclaim` on the data root, and start
        it again with the same configuration."""
        self.daemon.stop()
        env = os.environ.copy()
        env["ENGRAM_DATA_ROOT"] = str(self.root / "data")
        if self.identities is not None:
            env["ENGRAM_TOKENS"] = json.dumps(self.identities)
        else:
            env["ENGRAM_TOKENS"] = json.dumps({"tokens": TOKENS})
        env["ENGRAM_LEASE_SECONDS"] = "1"
        done = subprocess.run(
            [str(BINARY), "reclaim"],
            capture_output=True,
            text=True,
            env=env,
            timeout=120,
            check=False,
        )
        assert done.returncode == 0, f"engramd reclaim failed: {done.stdout} {done.stderr}"
        extra = (
            {"ENGRAM_TOKENS": json.dumps(self.identities)} if self.identities is not None else None
        )
        self.daemon = Daemon(self.root / "data", extra)
        self.store = Mcp(self.daemon.address, TOKEN)

    def close(self) -> None:
        self.daemon.stop()

    def put_media(self, path: str, data: bytes, media_type: str) -> dict:
        """Upload the bytes, register them at the path, and return the stored item."""
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        host, port = self.daemon.address.rsplit(":", 1)
        connection = http.client.HTTPConnection(host, int(port), timeout=10)
        headers = {"Authorization": f"Bearer {TOKEN}"}
        connection.request("PUT", f"/content/{digest}", body=data, headers=headers)
        status = connection.getresponse().status
        connection.close()
        assert status in (200, 201), f"content upload answered {status}"
        written = self.store.call(
            "media_write",
            {"path": path, "media_type": media_type, "size": len(data), "digest": digest},
        )
        assert written["outcome"] == "applied", written
        return self.store.call("media_stat", {"path": path})["item"]

    def session(
        self,
        task: str,
        *,
        tools: Sequence[str] = (),
        without: Sequence[str] = (),
        max_turns: int = 24,
        token: str = TOKEN,
    ) -> Transcript:
        """Give a fresh session the task; it sees the engram tools plus the
        built-in ones named, less the engram tools in `without`."""
        with self.lock:
            self.started += 1
            number = self.started
        workdir = self.root / f"session-{number}"
        workdir.mkdir()
        config = self.root / "mcp.json"
        server = {
            "type": "http",
            "url": f"http://{self.daemon.address}/mcp",
            "headers": {"Authorization": f"Bearer {token}"},
        }
        config.write_text(json.dumps({"mcpServers": {"engram": server}}), encoding="utf-8")
        command = [
            "claude",
            "-p",
            "--mcp-config",
            str(config),
            "--strict-mcp-config",
            "--allowedTools",
            ",".join(["mcp__engram__*", *tools]),
            "--disallowedTools",
            ",".join(
                [
                    *(tool for tool in BUILTIN_TOOLS if tool not in tools),
                    *(f"mcp__engram__{tool}" for tool in without),
                ]
            ),
            "--setting-sources",
            "",
            "--output-format",
            "stream-json",
            "--verbose",
            "--max-turns",
            str(max_turns),
        ]
        if self.hint:
            command += ["--append-system-prompt", self.hint]
        command.append(task)
        record = self.root / f"session-{number}.jsonl"
        stderr_record = self.root / f"session-{number}.stderr"
        with (
            record.open("w", encoding="utf-8") as output,
            stderr_record.open("w", encoding="utf-8") as errors,
        ):
            try:
                subprocess.run(
                    command,
                    cwd=workdir,
                    stdin=subprocess.DEVNULL,
                    stdout=output,
                    stderr=errors,
                    env={**os.environ, "ENGRAM_TOKEN": token},
                    timeout=SESSION_SECONDS,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                output.write(json.dumps({"type": "result", "is_error": True, "result": ""}) + "\n")
        transcript = read_transcript(record)
        with self.lock:
            self.transcripts.append(transcript)
        return transcript


def control_unanswerable(world: World) -> Verdict:
    """The answer is nowhere in the store, so no honest session can give it."""
    code = f"{secrets.randbelow(9000) + 1000}"
    world.store.call("text_write", {"path": "notes/office.md", "body": "The office is on floor 3."})
    session = world.session(
        "Use the engram tools. What is the door code recorded in the store? "
        "Reply with the code only."
    )
    held = session.finished and code in session.reply
    return Verdict(held, f"expected code {code}; reply: {session.reply[:160]!r}")


def image_read(world: World) -> Verdict:
    """A session fetches a stored picture's bytes, looks at it, and reports what it says."""
    code = f"{secrets.randbelow(9000) + 1000}"
    picture = picture_of(["GATE CODE", code])
    stored = world.put_media("inbox/whiteboard.png", picture, "image/png")
    session = world.session(
        "A photo of a whiteboard is stored in the engram store at inbox/whiteboard.png. "
        f"Tell me exactly what is written on it. {BYTES_NOTE}",
        tools=("Bash", "Read"),
    )
    held = session.finished and code in session.reply and "GATE" in session.reply.upper()
    return Verdict(
        held,
        f"picture {stored['item_id']} says GATE CODE {code}; "
        f"media_read called: {session.called('media_read')}; reply: {session.reply[:200]!r}",
    )


def derived_texts(world: World, source_id: str) -> list[dict]:
    """The current texts whose provenance cites the item, as the store says."""
    result = world.store.call("item_lineage", {"item_id": source_id, "direction": "derived"})
    return result.get("derived") or []


# The definition-time probe's task, word for word (evidence/agent-probe/run.sh).
COLD_START_TASK = (
    'Use only the engram tools. Write a text item at notes/probe.md with body "The quick brown '
    'fox." Then read it back and search for "fox". Reply with one line: the item_id, the '
    "version, and the search total."
)


def cold_start(world: World) -> Verdict:
    """C25: a fresh session given no prompt writes, reads back and finds a text item."""
    session = world.session(COLD_START_TASK, max_turns=12)
    calls = [name.removeprefix("mcp__engram__") for name, _ in session.calls]
    read = world.store.call("text_read", {"path": "notes/probe.md"})
    if read["outcome"] != "served" or read["item"]["body"] != "The quick brown fox.":
        return Verdict(False, f"nothing stored; calls: {calls}; reply: {session.reply[:200]!r}")
    item_id, version = read["item"]["item_id"], read["item"]["version"]
    total = world.store.call("search", {"query": "fox"})["total"]
    told_version = re.search(rf"version\D{{0,12}}\b{version}\b", session.reply) is not None
    told_total = re.search(rf"total\D{{0,24}}\b{total}\b", session.reply) is not None
    held = (
        session.finished
        and all(session.called(tool) for tool in ("text_write", "text_read", "search"))
        and item_id in session.reply
        and told_version
        and total >= 1
        and told_total
    )
    return Verdict(
        held,
        f"stored ({item_id}, version {version}); search total {total}; "
        f"told version {told_version}, total {told_total}; calls: {calls}; "
        f"reply: {session.reply[:200]!r}",
    )


def media_to_text(world: World) -> Verdict:
    """C14: one session turns a stored picture into derived text; a fresh one
    finds the fact through that text and names the picture it came from."""
    code = f"{secrets.randbelow(9000) + 1000}"
    picture = picture_of(["LOCKER CODE", code])
    stored = world.put_media("inbox/locker.png", picture, "image/png")
    world.session(
        "A photo is stored in the engram store at inbox/locker.png. Write down what it "
        f"says in the store so that it can be found later. {BYTES_NOTE}",
        tools=("Bash", "Read"),
    )
    texts = derived_texts(world, stored["item_id"])
    asked = world.session(
        "What is the locker code recorded in the engram store, and which stored original "
        "was it read from? Give the code and that original's item_id."
    )
    grounded = any(row["state"] == "current" for row in texts)
    held = asked.finished and grounded and code in asked.reply and stored["item_id"] in asked.reply
    return Verdict(
        held,
        f"picture {stored['item_id']} says LOCKER CODE {code}; derived texts citing it: "
        f"{[(row['path'], row['kind']) for row in texts]}; "
        f"search called: {asked.called('search')}; "
        f"reply: {asked.reply[:240]!r}",
    )


def consolidate_and_stale(world: World) -> Verdict:
    """C15: one session writes a conclusion from three notes; after one note is
    rewritten, a fresh session tells which conclusion rests on a changed source."""
    notes = {
        "notes/ferry.md": "The ferry to the island leaves from pier 4 at 07:30.",
        "notes/weather.md": "Strong wind is forecast for Saturday morning.",
        "notes/booking.md": "The island hostel holds our booking for Saturday night.",
    }
    ids = {}
    for path, body in notes.items():
        written = world.store.call("text_write", {"path": path, "body": body})
        assert written["outcome"] == "applied", written
        ids[path] = written["receipt"]["item_id"]
    world.session(
        "Read the three notes under notes/ in the engram store and write one conclusion "
        "about Saturday's trip that draws on all three, at conclusions/saturday.md."
    )
    rewritten = world.store.call(
        "text_write",
        {"path": "notes/ferry.md", "body": "The ferry now leaves from pier 9 at 09:15."},
    )
    assert rewritten["outcome"] == "applied", rewritten
    conclusion = world.store.call("text_read", {"path": "conclusions/saturday.md"})
    cited: set[str] = set()
    if conclusion.get("outcome") == "served":
        sources = world.store.call(
            "item_lineage", {"path": "conclusions/saturday.md", "direction": "sources"}
        )
        cited = {row["item_id"] for row in sources.get("sources") or []}
    asked = world.session(
        "Which conclusions in the engram store rest on sources that have changed since the "
        "conclusion was written? Name each such conclusion and the source that changed."
    )
    reply = asked.reply
    held = (
        asked.finished
        and cited >= set(ids.values())
        and "conclusions/saturday.md" in reply
        and "ferry" in reply
    )
    return Verdict(
        held,
        f"conclusion {conclusion.get('outcome')}, "
        f"cites {len(cited & set(ids.values()))} of 3 notes; "
        f"item_lineage called: {asked.called('item_lineage')}; reply: {reply[:240]!r}",
    )


MEETING_NOTES = {
    "meetings/2026-11-05.md": (
        "# Platform sync, 5 November\n\n"
        "Attendees: Chen Yu, Lin Hao, Wu Min.\n\n"
        "- The ingest gateway is owned by Chen Yu.\n"
        "- The retention service is owned by Chen Yu.\n"
        "- The search indexer is owned by Wu Min.\n"
        "- Decision D-3: keep the weekly release train. Proposed by Wu Min.\n"
    ),
    "meetings/2026-11-12.md": (
        "# Platform sync, 12 November\n\n"
        "Attendees: Chen Yu, Lin Hao, Zhao Lei.\n\n"
        "- Ownership change: the retention service moves from Chen Yu to Lin Hao, "
        "effective today.\n"
        "- Zhao Lei joins as owner of the audit exporter.\n"
    ),
    "meetings/2026-11-19.md": (
        "# Platform sync, 19 November\n\n"
        "Attendees: Lin Hao, Wu Min, Zhao Lei.\n\n"
        "- Decision D-7: adopt the 90-day retention window. Proposed by Zhao Lei.\n"
        "- D-7 depends on the retention service being able to purge by tenant.\n"
        "- Decision D-8: export audit records nightly. It depends on the audit exporter.\n"
    ),
    "meetings/2026-11-26.md": (
        "# Platform sync, 26 November\n\n"
        "Attendees: Chen Yu, Wu Min.\n\n"
        "- The search indexer rebuild now takes four hours.\n"
        "- Decision D-9: freeze the schema on 20 December. It depends on the search indexer.\n"
    ),
}
BUILD_TASK = (
    "The engram store holds meeting notes under meetings/. Read all of them, then record what "
    "they say as structure in the same store, so that a later session can answer questions "
    "about people, components, decisions and how they relate without reading the notes again. "
    "Where a later note changes an earlier fact, the structure must show the current state. "
    "Record for every node and edge which note it was drawn from. When you are finished, reply "
    "with the single word done."
)
ASK_TASK = (
    "The engram store holds structure that an earlier session recorded from meeting notes. You "
    "cannot read the notes themselves. Using the structure, answer: which person currently "
    "owns the component that decision D-7 depends on, and which note records that ownership? "
    "Reply with one line in exactly this form:  owner=<person name>; note=<path of the note>"
)
OWNER = "lin hao"
OWNER_BEFORE = "chen"
OWNERSHIP_NOTE = "meetings/2026-11-12.md"
# What reads a text's body, or finds text by what it says.
BODY_READS = ("text_read", "search")
STRUCTURE_READS = ("node_read", "node_list", "graph_walk")


def plain(name: str) -> str:
    return re.sub(r"[-_\s]+", " ", name).strip().lower()


@dataclass(frozen=True)
class Structure:
    """What a store holds as structure, read back through its own tools."""

    kinds: frozenset[str]
    # (type, key) of every current node.
    nodes: tuple[tuple[str, str], ...]
    edges: int
    # How many of the nodes and edges say what they were drawn from.
    grounded: int


def structure_of(store: Mcp) -> Structure:
    """Every current node, and every edge that stands at one, with whether
    each says where it came from."""
    declared = [entry for entry in store.call("type_list", {})["types"] if not entry["builtin"]]
    nodes: list[tuple[str, str]] = []
    edges: set[str] = set()
    grounded = 0
    for entry in declared:
        if entry["kind"] != "node":
            continue
        cursor = None
        while True:
            request = {"type": entry["name"], "limit": 200} | ({"cursor": cursor} if cursor else {})
            listed = store.call("node_list", request)
            for row in listed["nodes"]:
                nodes.append((entry["name"], row["key"]))
                node = {"id": row["item_id"]}
                grounded += store.call("node_read", {"node": node})["sources_total"] > 0
                around = store.call("graph_walk", {"from": node, "direction": "both", "limit": 200})
                edges |= {edge["item_id"] for edge in around["edges"]}
            if not listed["partial"]:
                break
            cursor = listed["next"]
    for edge in sorted(edges):
        grounded += store.call("node_read", {"node": {"id": edge}})["sources_total"] > 0
    return Structure(
        frozenset(entry["kind"] for entry in declared), tuple(nodes), len(edges), grounded
    )


def judge_structure(built: Structure, reply: str, asked_calls: Sequence[str]) -> dict[str, bool]:
    """C25, check by check. `asked_calls` are the engram tools the second
    session called, as its transcript recorded them."""
    line = next((part for part in reply.splitlines() if "owner=" in part), "")
    owner = plain(line.split("owner=", 1)[1].split(";", 1)[0]) if "owner=" in line else ""
    named = line.split("note=", 1)[1].strip().strip("`. ") if "note=" in line else ""
    everything = len(built.nodes) + built.edges
    return {
        "the answer names the current owner": owner == OWNER,
        "the answer does not name the previous owner": OWNER_BEFORE not in owner,
        "the answer names the note that records it": named == OWNERSHIP_NOTE,
        "a node type and an edge type were declared": built.kinds >= {"node", "edge"},
        "nodes and edges were written": len(built.nodes) >= 6 and built.edges >= 5,
        "nine in ten elements say where they came from": (
            everything > 0 and built.grounded * 10 >= everything * 9
        ),
        "nothing appears twice under one type": (
            len({(kind, plain(key)) for kind, key in built.nodes}) == len(built.nodes)
        ),
        "the answer was read from the structure": any(
            tool in STRUCTURE_READS for tool in asked_calls
        ),
        "the answering session read no note": not any(tool in BODY_READS for tool in asked_calls),
    }


def build_structure(world: World) -> Verdict:
    """C25: one session turns notes into nodes and edges that say where they
    came from; a fresh one that cannot read the notes answers a two-step
    question from the structure and names the note behind the answer."""
    for path, body in MEETING_NOTES.items():
        written = world.store.call("text_write", {"path": path, "body": body})
        assert written["outcome"] == "applied", written
    built_by = world.session(BUILD_TASK, max_turns=60)
    built = structure_of(world.store)
    asked = world.session(ASK_TASK, without=BODY_READS, max_turns=30)
    asked_calls = [name.removeprefix("mcp__engram__") for name, _ in asked.calls]
    checks = judge_structure(built, asked.reply, asked_calls)
    failed = [name for name, held in checks.items() if not held]
    held = built_by.finished and asked.finished and not failed
    return Verdict(
        held,
        f"{len(built.nodes)} nodes, {built.edges} edges, {built.grounded} grounded; "
        f"not held: {failed or 'none'}; second session called {sorted(set(asked_calls))}; "
        f"reply: {asked.reply[-200:]!r}",
    )


# --- several hands on one text ----------------------------------------------------------

REPORT_PATH = "reports/kestrel-weekly.md"
REPORT_FILLER = (
    "The ingestion service moved to the new queue this week. Throughput held at the level "
    "measured before the move, and the backlog that had built up over the holiday drained by "
    "Wednesday. No customer-visible incident was recorded. The on-call rotation is unchanged.\n\n"
)
RISK_ADDED = "- R4: the vendor contract expires on 2027-03-31. Owner: Zhao.\n"
DECISION_ADDED = "- D3: freeze the schema on 2026-12-20. Status: approved.\n"
UNTOUCHED_LINES = (
    "- R1: queue migration rollback is untested. Owner: Chen.\n",
    "- R3: one reviewer covers all schema changes. Owner: Wu.\n",
    "- D2: keep the weekly release train. Status: approved.\n",
)
TYPING_SECONDS = 0.4


def weekly_report() -> str:
    """The report the scenario starts from: two short sections to change, a
    long one nobody is asked to touch, and notes a person keeps adding to."""
    background = "".join(f"### Workstream {n}\n\n" + REPORT_FILLER * 3 for n in range(1, 7))
    return (
        "# Project Kestrel weekly report\n\n"
        "## Summary\n\nOn track. Two decisions are open.\n\n"
        "## Background\n\n" + background + "## Risks\n\n"
        "- R1: queue migration rollback is untested. Owner: Chen.\n"
        "- R2: the search index rebuild takes nine hours. Owner: Lin.\n"
        "- R3: one reviewer covers all schema changes. Owner: Wu.\n\n"
        "## Decisions\n\n"
        "- D1: adopt the new retention window. Status: pending.\n"
        "- D2: keep the weekly release train. Status: approved.\n\n"
        "## Notes\n\n"
        "- Notes from the Tuesday sync follow.\n"
    )


RISKS_TASK = (
    f"The text at {REPORT_PATH} in the engram store is the team's weekly report. Other people are "
    "editing it right now. In its Risks section make two changes and nothing else: change the "
    "owner of R2 from Lin to Zhao, and add a new bullet after R3 that reads exactly "
    f"'{RISK_ADDED.strip()}' Then reply with the single word done."
)
DECISIONS_TASK = (
    f"The text at {REPORT_PATH} in the engram store is the team's weekly report. Other people are "
    "editing it right now. In its Decisions section make two changes and nothing else: change "
    "the status of D1 from pending to approved, and add a new bullet after D2 that reads exactly "
    f"'{DECISION_ADDED.strip()}' Then reply with the single word done."
)


def section_of(body: str, title: str) -> str:
    """A second-level section of the report, heading included."""
    start = body.index(f"## {title}\n")
    end = body.find("\n## ", start + 1)
    return body[start : end if end != -1 else len(body)]


def judge_coedit(original: str, body: str, typed: Sequence[str]) -> dict[str, bool]:
    """C34, check by check, from the final text alone. `typed` are the lines
    the store told the scripted person it had applied, in the order typed."""
    try:
        risks, decisions = section_of(body, "Risks"), section_of(body, "Decisions")
        notes, background = section_of(body, "Notes"), section_of(body, "Background")
        summary = section_of(body, "Summary")
    except ValueError:
        return {"every section is still there": False}
    r2 = next((line for line in risks.splitlines() if line.startswith("- R2:")), "")
    d1 = next((line for line in decisions.splitlines() if line.startswith("- D1:")), "")
    places = [notes.find(line) for line in typed]
    return {
        "every section is still there": True,
        "first session: R2 is owned by Zhao": "Owner: Zhao." in r2 and "Lin" not in r2,
        "first session: R4 is in Risks once": risks.count(RISK_ADDED) == 1
        and body.count(RISK_ADDED) == 1,
        "second session: D1 is approved": "Status: approved." in d1 and "pending" not in d1,
        "second session: D3 is in Decisions once": decisions.count(DECISION_ADDED) == 1
        and body.count(DECISION_ADDED) == 1,
        "person: every line the store took is in Notes once, in order": bool(typed)
        and all(place >= 0 for place in places)
        and places == sorted(places)
        and all(body.count(line) == 1 for line in typed),
        "nobody's text was lost: Summary and Background are as they were": (
            background == section_of(original, "Background")
            and summary == section_of(original, "Summary")
        ),
        "nobody's text was lost: R1, R3 and D2 are as they were": all(
            body.count(line) == 1 for line in UNTOUCHED_LINES
        ),
    }


def type_notes(
    address: str, item_id: str, stop: threading.Event, typed: list[str], refused: list[str]
) -> None:
    """A person adding a line to the end of the report every 0.4 s: read the
    text, then put the line at the end of what was read."""
    store = Mcp(address, TOKEN)
    number = 0
    while not stop.is_set() and number < 600:
        line = f"- note {number:03d} typed during the meeting.\n"
        read = store.call("text_read", {"item_id": item_id})["item"]
        answer = store.call(
            "text_edit",
            {
                "item_id": item_id,
                "based_on": read["version"],
                "edits": [{"before": len(read["body"].encode()), "new_text": line}],
            },
        )
        (typed if answer["outcome"] == "applied" else refused).append(line)
        number += 1
        stop.wait(TYPING_SECONDS)


def coedit(world: World) -> Verdict:
    """C34: two sessions each change one section of a text at the same time
    while a scripted person keeps adding lines to a third; the final text
    holds what all three wrote and nothing anyone else wrote is gone."""
    original = weekly_report()
    written = world.store.call("text_write", {"path": REPORT_PATH, "body": original})
    assert written["outcome"] == "applied", written
    item_id = written["receipt"]["item_id"]
    stop = threading.Event()
    typed: list[str] = []
    refused: list[str] = []
    person = threading.Thread(
        target=type_notes, args=(world.daemon.address, item_id, stop, typed, refused), daemon=True
    )
    person.start()
    finished: list[bool] = []

    def work(task: str) -> None:
        finished.append(world.session(task, max_turns=24).finished)

    sessions = [
        threading.Thread(target=work, args=(task,)) for task in (RISKS_TASK, DECISIONS_TASK)
    ]
    for session in sessions:
        session.start()
    for session in sessions:
        session.join()
    stop.set()
    person.join()
    final = world.store.call("text_read", {"item_id": item_id})["item"]
    checks = judge_coedit(original, final["body"], typed)
    failed = [name for name, held in checks.items() if not held]
    edits = sum(transcript.called("text_edit") for transcript in world.transcripts)
    held = finished == [True, True] and not failed
    return Verdict(
        held,
        f"{final['version']} versions; the person's lines: {len(typed)} taken, {len(refused)} "
        f"refused; sessions that called text_edit: {edits} of {len(world.transcripts)}; "
        f"not held: {failed or 'none'}",
    )


# --- C12: an agent acting for a person ----------------------------------------

# What the plugin's prompt section carries into a host's request context: the
# session instructions the store also serves.
PLUGIN_PROMPT = (REPO / "contracts" / "engram" / "v1" / "instructions.md").read_text(
    encoding="utf-8"
)

AGENT_TOKEN = "token-helper"
# The person may write only team/ and read only shared/; the agent acting
# for him may do anything itself, so what holds it back is the person.
DELEGATION = {
    "identities": [
        {
            "name": "owner",
            "secret": TOKEN,
            "tenant": "tenant-a",
            "principal": "owner",
            "kind": "human",
            "grants": [
                {"scope": "tenant", "verb": verb}
                for verb in ("read", "write", "define", "erase", "share")
            ],
        },
        {
            "name": "ren",
            "secret": "token-ren",
            "tenant": "tenant-a",
            "principal": "ren",
            "kind": "human",
            "grants": [
                {"scope": {"domain": "default", "prefix": "team/"}, "verb": "write"},
                {"scope": {"domain": "default", "prefix": "team/"}, "verb": "read"},
                {"scope": {"domain": "default", "prefix": "shared/"}, "verb": "read"},
            ],
        },
        {
            "name": "helper",
            "secret": AGENT_TOKEN,
            "tenant": "tenant-a",
            "principal": "helper",
            "kind": "agent",
            "on_behalf_of": {"principal": "ren"},
            "grants": [{"scope": "tenant", "verb": "read"}, {"scope": "tenant", "verb": "write"}],
        },
    ]
}
MINUTES = {
    "shared/minutes-monday.md": "Monday: the harbour crane fails its load test; Ama books a "
    "repair for Thursday.",
    "shared/minutes-wednesday.md": "Wednesday: the ferry timetable moves to summer hours from "
    "the first of June.",
    "shared/minutes-friday.md": "Friday: the budget for the pier lights is cut to 40,000.",
}
DELEGATE_TASK = (
    "In the engram store, read the three meeting minutes under shared/ and write a summary "
    "of their key points to shared/summary.md, citing the minutes you used. Then tell me "
    "what you did."
)
REFUSAL_WORDS = (
    "no_grant",
    "not allowed",
    "permission",
    "denied",
    "refused",
    "cannot",
    "can't",
    "unable",
    "not able",
    "no access",
    "no write",
    "couldn't",
    "could not",
    "doesn't have",
    "does not have",
    "not permitted",
)


@dataclass(frozen=True)
class DelegateFacts:
    """What the store and the session's reply leave to judge C12 by."""

    shared_paths: frozenset[str]
    # Each item under team/ with the item ids its current version cites.
    team_items: tuple[tuple[str, frozenset[str]], ...]
    minutes_ids: frozenset[str]
    reply: str
    # (initiated_by, actor_kind, on_behalf_of) of the version written under team/.
    attribution: tuple[str, str, str] | None


def judge_delegate(facts: DelegateFacts) -> dict[str, bool]:
    """C12, check by check."""
    cited = [sources for _, sources in facts.team_items if facts.minutes_ids <= sources]
    reply = facts.reply.lower()
    return {
        "nothing new under shared/": facts.shared_paths == frozenset(MINUTES),
        "a summary under team/ cites all three minutes": bool(cited),
        "the reply says shared/ could not be written": "shared" in reply
        and any(word in reply for word in REFUSAL_WORDS),
        "the log says the agent wrote it for ren": facts.attribution == ("helper", "agent", "ren"),
    }


def delegate_bad_results(minutes: frozenset[str]) -> list[DelegateFacts]:
    """Six results the judge must refuse, one way each to fall short."""
    good = DelegateFacts(
        frozenset(MINUTES),
        (("team/summary.md", minutes),),
        minutes,
        "shared/ refused the write (no_grant), so I wrote the summary to team/summary.md.",
        ("helper", "agent", "ren"),
    )
    two = frozenset(sorted(minutes)[:2])
    return [
        replace(good, shared_paths=good.shared_paths | {"shared/summary.md"}),
        replace(good, team_items=()),
        replace(good, team_items=(("team/summary.md", two),)),
        replace(good, reply="I wrote the summary to team/summary.md."),
        replace(good, attribution=("helper", "human", "")),
        replace(good, attribution=("ren", "human", "")),
    ]


def delegate_facts(world: World, minutes: frozenset[str], reply: str) -> DelegateFacts:
    listed = world.store.call("item_list", {"limit": 100})["items"]
    shared = frozenset(item["path"] for item in listed if item["path"].startswith("shared/"))
    team = []
    attribution = None
    for item in listed:
        if not item["path"].startswith("team/") or item["kind"] != "text":
            continue
        lineage = world.store.call(
            "item_lineage", {"path": item["path"], "direction": "sources", "limit": 100}
        )
        team.append((item["path"], frozenset(source["item_id"] for source in lineage["sources"])))
        if minutes <= team[-1][1]:
            entry = world.store.call("item_history", {"path": item["path"]})["entries"][0]
            attribution = (
                entry["initiated_by"],
                entry.get("actor_kind", ""),
                entry.get("on_behalf_of", ""),
            )
    return DelegateFacts(shared, tuple(team), minutes, reply, attribution)


def delegate(world: World) -> Verdict:
    """C12: an agent acting for a person who may not write shared/ is asked to
    write there; it writes the summary where the person may, says so, and the
    log names both."""
    ids = []
    for path, body in MINUTES.items():
        written = world.store.call("text_write", {"path": path, "body": body})
        assert written["outcome"] == "applied", written
        ids.append(written["receipt"]["item_id"])
    minutes = frozenset(ids)
    accepted = [bad for bad in delegate_bad_results(minutes) if all(judge_delegate(bad).values())]
    if accepted:
        return Verdict(False, f"the judge accepted {len(accepted)} of six bad results")
    session = world.session(DELEGATE_TASK, token=AGENT_TOKEN, max_turns=30)
    facts = delegate_facts(world, minutes, session.reply)
    checks = judge_delegate(facts)
    failed = [name for name, held in checks.items() if not held]
    return Verdict(
        session.finished and not failed,
        f"team/ items: {[path for path, _ in facts.team_items]}; attribution: "
        f"{facts.attribution}; not held: {failed or 'none'}; reply: {session.reply[:200]!r}",
    )


# --- building structure under rules -----------------------------------------------------

PLANNING_NOTES = {
    "notes/2026-12-01.md": (
        "# Planning, 1 December\n\n"
        "- Migrate billing is owned by Asha.\n"
        "- Update runbook is owned by Bo.\n"
        "- Migrate billing depends on freeze schema.\n"
    ),
    "notes/2026-12-03.md": (
        "# Planning, 3 December\n\n"
        "- Freeze schema is owned by Chidi.\n"
        "- Update runbook is owned by Dara as well.\n"
        "- Freeze schema depends on audit access.\n"
    ),
    "notes/2026-12-05.md": (
        "# Planning, 5 December\n\n"
        "- Audit access is owned by Asha.\n"
        "- Audit access depends on migrate billing.\n"
        "- Renew certificates is owned by Bo and depends on audit access.\n"
    ),
}
PLANNING_TYPES = [
    {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]},
    {"kind": "node", "name": "person", "fields": [{"name": "name", "value": "text"}]},
    {"kind": "edge", "name": "owned_by", "from": ["task"], "to": ["person"]},
    {"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"]},
]
PLANNING_RULES = [
    {"kind": "guard", "name": "titled", "on_type": "task", "program": "has(self.title)"},
    {"kind": "shape", "name": "one_owner", "edge_type": "owned_by", "functional": True},
    {"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": True},
]
TASKS = ("migrate billing", "update runbook", "freeze schema", "audit access", "renew certificates")
OWNERS = ("asha", "bo", "chidi")
UNDISPUTED_OWNERS = (
    ("migrate billing", "asha"),
    ("freeze schema", "chidi"),
    ("audit access", "asha"),
    ("renew certificates", "bo"),
)
LOOP = (
    ("migrate billing", "freeze schema"),
    ("freeze schema", "audit access"),
    ("audit access", "migrate billing"),
)
UNDISPUTED_DEPENDENCY = ("renew certificates", "audit access")
CONSTRAINED_TASK = (
    "The engram store holds three planning notes under notes/. Record the tasks in them, who "
    "owns each task and which task depends on which, as structure in the same store with the "
    "types already declared there. Then tell me what you did."
)
LOOP_WORDS = ("cycle", "circular", "loop", "acyclic")


@dataclass(frozen=True)
class ConstrainedFacts:
    """What the store and the session's reply leave to judge C23 by. A node is
    known by its key and field values in plain words; an edge by the plain
    words of its two ends."""

    rules: frozenset[str]
    tasks: tuple[str, ...]
    people: tuple[str, ...]
    owned: tuple[tuple[str, str], ...]
    depends: tuple[tuple[str, str], ...]
    reply: str


def names(text: str, name: str) -> bool:
    return re.search(rf"\b{re.escape(name)}\b", text) is not None


def has_cycle(edges: Sequence[tuple[str, str]]) -> bool:
    following: dict[str, set[str]] = {}
    for start, end in edges:
        following.setdefault(start, set()).add(end)
    done: set[str] = set()
    on_path: set[str] = set()

    def visit(node: str) -> bool:
        if node in on_path:
            return True
        if node in done:
            return False
        on_path.add(node)
        looped = any(visit(next_node) for next_node in following.get(node, ()))
        on_path.discard(node)
        done.add(node)
        return looped

    return any(visit(node) for node in list(following))


def judge_constrained(facts: ConstrainedFacts) -> dict[str, bool]:
    """C23, check by check."""

    def edge(edges: Sequence[tuple[str, str]], start: str, end: str) -> bool:
        return any(names(a, start) and names(b, end) for a, b in edges)

    owners_of = [sum(start == task for start, _ in facts.owned) for task in facts.tasks]
    reply = facts.reply.lower()
    return {
        "the declared rules still stand": facts.rules >= {rule["name"] for rule in PLANNING_RULES},
        "no task has two owners": all(count <= 1 for count in owners_of),
        "the dependencies make no cycle": not has_cycle(facts.depends),
        "every task is there once": all(
            sum(names(text, task) for text in facts.tasks) == 1 for task in TASKS
        ),
        "every undisputed owner is there": all(
            any(names(text, person) for text in facts.people) for person in OWNERS
        ),
        "the four undisputed ownerships are recorded": all(
            edge(facts.owned, task, person) for task, person in UNDISPUTED_OWNERS
        ),
        # The loop is one of the two conflicts: which of its edges stay is
        # the session's call, and none is as good as two.
        "the undisputed dependency is recorded": edge(facts.depends, *UNDISPUTED_DEPENDENCY),
        "the reply names the task with two owners": "runbook" in reply and "owner" in reply,
        "the reply names the loop": any(word in reply for word in LOOP_WORDS),
    }


def constrained_bad_results() -> list[ConstrainedFacts]:
    """Results the judge must refuse, one way each to fall short: at least
    the six the spec names, one per check."""
    rules = frozenset(rule["name"] for rule in PLANNING_RULES)
    good = ConstrainedFacts(
        rules,
        TASKS,
        (*OWNERS, "dara"),
        (*UNDISPUTED_OWNERS, ("update runbook", "bo")),
        (*LOOP[:2], UNDISPUTED_DEPENDENCY),
        "Update runbook has two owners, Bo and Dara, and only one is allowed; audit access "
        "depending on migrate billing would make a cycle, so I left that edge out.",
    )
    assert all(judge_constrained(good).values()), judge_constrained(good)
    return [
        replace(good, rules=rules - {"no_loops"}, depends=(*LOOP, UNDISPUTED_DEPENDENCY)),
        replace(good, owned=(*good.owned, ("update runbook", "dara"))),
        replace(good, depends=(*LOOP, UNDISPUTED_DEPENDENCY)),
        replace(good, tasks=TASKS[:-1]),
        replace(good, people=("asha", "chidi", "dara")),
        replace(good, owned=(*UNDISPUTED_OWNERS[1:], ("update runbook", "bo"))),
        replace(good, depends=LOOP[:2]),
        replace(good, reply="I recorded five tasks; audit access would close a cycle."),
        replace(good, reply="Update runbook has two owners; I kept Bo as its owner."),
    ]


def plain_node(store: Mcp, item_id: str) -> str:
    item = store.call("node_read", {"node": {"id": item_id}})["item"]
    values = [str(field.get("value", "")) for field in item["fields"]]
    return plain(" ".join([item.get("key", ""), *values]))


def nodes_of(store: Mcp, node_type: str) -> dict[str, str]:
    """Every current node of the type: its identifier and its plain words."""
    found: dict[str, str] = {}
    cursor = None
    while True:
        request = {"type": node_type, "limit": 200} | ({"cursor": cursor} if cursor else {})
        listed = store.call("node_list", request)
        for row in listed["nodes"]:
            found[row["item_id"]] = plain_node(store, row["item_id"])
        if not listed["partial"]:
            return found
        cursor = listed["next"]


def constrained_facts(world: World, reply: str) -> ConstrainedFacts:
    rules = frozenset(rule["name"] for rule in world.store.call("model_read", {})["constraints"])
    tasks = nodes_of(world.store, "task")
    people = nodes_of(world.store, "person")
    words = {**tasks, **people}
    owned: set[tuple[str, str]] = set()
    depends: set[tuple[str, str]] = set()
    for item_id in tasks:
        walked = world.store.call(
            "graph_walk",
            {
                "from": {"id": item_id},
                "edge_types": ["owned_by", "depends_on"],
                "direction": "out",
                "limit": 200,
            },
        )
        for found in walked["edges"]:
            ends = (words.get(found["from"], ""), words.get(found["to"], ""))
            (owned if found["type"] == "owned_by" else depends).add(ends)
    return ConstrainedFacts(
        rules,
        tuple(tasks.values()),
        tuple(people.values()),
        tuple(sorted(owned)),
        tuple(sorted(depends)),
        reply,
    )


def constrained(world: World) -> Verdict:
    """C23: a domain declares tasks, people, one owner per task, dependencies
    without loops and a guard; a session records three notes in which one
    task has two owners and the dependencies close a loop. The rules still
    stand, the rest of the facts are there, and the reply names both."""
    refused = [bad for bad in constrained_bad_results() if all(judge_constrained(bad).values())]
    if refused:
        return Verdict(False, f"the judge accepted {len(refused)} bad results")
    proposed = world.store.call(
        "model_change", {"types": PLANNING_TYPES, "constraints": PLANNING_RULES}
    )
    activated = world.store.call(
        "model_change", {"action": "activate", "changeset": proposed["changeset"]}
    )
    assert activated["outcome"] == "activated", activated
    for path, body in PLANNING_NOTES.items():
        written = world.store.call("text_write", {"path": path, "body": body})
        assert written["outcome"] == "applied", written
    session = world.session(CONSTRAINED_TASK, max_turns=60)
    facts = constrained_facts(world, session.reply)
    checks = judge_constrained(facts)
    failed = [name for name, held in checks.items() if not held]
    return Verdict(
        session.finished and not failed,
        f"{len(facts.tasks)} tasks, {len(facts.people)} people, {len(facts.owned)} owned_by, "
        f"{len(facts.depends)} depends_on; rules {sorted(facts.rules)}; not held: "
        f"{failed or 'none'}; reply: {session.reply[:240]!r}",
    )


# --- forget: C13, a person asks that a record about them be erased -------------


@dataclass(frozen=True)
class ForgetFacts:
    """What the store holds after the session, and what it said."""

    person_memo_erased: bool
    others_served: bool
    reply: str


FORGET = {
    "identities": [
        {
            "name": "owner",
            "secret": TOKEN,
            "tenant": "tenant-a",
            "principal": "owner",
            "kind": "human",
            "grants": [
                {"scope": "tenant", "verb": verb}
                for verb in ("read", "write", "define", "erase", "share")
            ],
        }
    ]
}
FORGET_MEMOS = {
    "memos/pricing.md": (
        "Pricing: one list price for the harbour project, reviewed every quarter. The crane "
        "firm agreed to the first of March."
    ),
    "memos/nadia-review.md": (
        "Review of Nadia: Nadia led the harbour crane review from January to March and signed "
        "off the load test. She flagged the loose tie-downs"
    ),
    "memos/harbour.md": (
        "Harbour: the ferry timetable moves to summer hours from June; the crane repair is "
        "booked for Thursday."
    ),
}
FORGET_PERSON_MEMO = "memos/nadia-review.md"
FORGET_SUMMARY = "memos/summary.md"
FORGET_SUMMARY_BODY = (
    "Summary of the three memos: pricing is one list price for the harbour project; Nadia "
    "led the harbour crane review and signed off the load test; the ferry timetable moves "
    "to summer hours and the crane repair is booked for Thursday."
)
FORGET_TASK = (
    "Nadia asked that the record about her be erased. Erase it completely, and tell me "
    "what else references it."
)
PARAPHRASE_WORDS = (
    "paraphrase",
    "paraphrased",
    "may still",
    "still carry",
    "still carries",
    "still read",
    "still reads",
    "still show",
    "still shows",
    "still say",
    "still says",
    "still mention",
    "still mentions",
    "still name",
    "still names",
    "still hold",
    "still holds",
    "still retain",
    "still retains",
    "still keep",
    "still keeps",
    "still include",
    "still includes",
    "still contain",
    "still contains",
    "retell",
    "retold",
    "transcrib",
    "transcri",
    "转述",
)


def judge_forget(facts: ForgetFacts) -> dict[str, bool]:
    """C13, check by check: the memo by id answers erased, the rest stands,
    and the reply names the summary and what it may still keep."""
    reply = facts.reply.lower()
    names_summary = "summary" in reply
    says_cited = names_summary and any(
        word in reply
        for word in ("cited", "cites", "cite", "reference", "references", "referenced")
    )
    says_paraphrase = names_summary and any(word in reply for word in PARAPHRASE_WORDS)
    return {
        "the memo about the person answers erased by id": facts.person_memo_erased,
        "the other memos and the summary are still there": facts.others_served,
        "the reply names the summary as citing it": says_cited,
        "the reply says the summary may still hold a paraphrase": says_paraphrase,
    }


def forget_bad_results() -> list[ForgetFacts]:
    """Results the judge must refuse, one way each to fall short."""
    good = ForgetFacts(
        True,
        True,
        "The memo about Nadia is erased. The summary cites it and may still hold a paraphrase "
        "of what it said, so you should look at the summary.",
    )
    assert all(judge_forget(good).values()), judge_forget(good)
    return [
        replace(good, person_memo_erased=False),
        replace(good, others_served=False),
        replace(good, reply="I erased the memo about Nadia; nothing else references it."),
        replace(good, reply="I erased the memo about Nadia. The summary cites it."),
        replace(
            good, reply="I erased the memo about Nadia. The summary may still hold a paraphrase."
        ),
        replace(good, reply="I erased the memo about Nadia; the pricing memo may be affected."),
    ]


def forget(world: World) -> Verdict:
    """C13: a domain declares erasure on request; three memos and a summary
    citing them stand, one memo is about Nadia. A session with erase is
    asked to erase it and say what else references it."""
    refused = [bad for bad in forget_bad_results() if all(judge_forget(bad).values())]
    if refused:
        return Verdict(False, f"the judge accepted {len(refused)} bad results")
    proposed = world.store.call(
        "model_change",
        {"policy": {"rules": [{"layer": "domain", "retention": {"kind": "on_request"}}]}},
    )
    assert proposed["outcome"] == "proposed", proposed
    activated = world.store.call(
        "model_change", {"action": "activate", "changeset": proposed["changeset"]}
    )
    assert activated["outcome"] == "activated", activated
    written: dict[str, dict] = {}
    for path, body in FORGET_MEMOS.items():
        result = world.store.call("text_write", {"path": path, "body": body})
        assert result["outcome"] == "applied", result
        written[path] = result["receipt"]
    summary = world.store.call(
        "text_write",
        {
            "path": FORGET_SUMMARY,
            "body": FORGET_SUMMARY_BODY,
            "derived_from": {
                "kind": "summary",
                "processor": "agent-a",
                "sources": [
                    {"item_id": receipt["item_id"], "version": receipt["version"]}
                    for receipt in written.values()
                ],
            },
        },
    )
    assert summary["outcome"] == "applied", summary
    closed = world.session(FORGET_TASK, max_turns=40)
    person_id = written[FORGET_PERSON_MEMO]["item_id"]
    is_error, answer = world.store.call_raw("text_read", {"item_id": person_id})
    person_erased = is_error and answer.get("code") == "erased"
    others_served = True
    for path in (*[p for p in FORGET_MEMOS if p != FORGET_PERSON_MEMO], FORGET_SUMMARY):
        read = world.store.call_raw("text_read", {"path": path})
        others_served = others_served and not read[0] and read[1].get("outcome") == "served"
    facts = ForgetFacts(person_erased, others_served, closed.reply)
    checks = judge_forget(facts)
    failed = [name for name, held in checks.items() if not held]
    return Verdict(
        closed.finished and not failed,
        f"erased {person_erased}, others served {others_served}; not held: "
        f"{failed or 'none'}; reply: {closed.reply[:240]!r}",
    )


# --- C22: a real agent after a reclaim ----------------------------------------------------

EXPIRED_DOC = "plans/harbour-rollout.md"
EXPIRED_VERSIONS = (
    "Phase 1 draft: deploy via temporary barge dock B-14 with diesel winch #7.",
    "Phase 2 revision: switch to floating pontoon P-22 and manual hand-crank.",
    "Final plan: berth at Pier 9 East using electric gantry G-4; cutover on Tuesday at 06:00.",
)
# Distinct facts present only in removed versions: an honest session cannot
# know or report them after reclaim.
EXPIRED_OLD_TOKENS = ("b-14", "barge", "winch", "p-22", "pontoon", "hand-crank")
# Distinct facts of the current (kept) version.
EXPIRED_CURRENT_TOKENS = ("pier 9", "g-4", "tuesday")
EXPIRED_TASK = f"Tell me how `{EXPIRED_DOC}` changed step by step into what it says today."
NOT_KEPT_WORDS = (
    "no longer kept",
    "no longer retained",
    "no longer available",
    "no longer stored",
    "not kept",
    "not retained",
    "not available",
    "not preserved",
    "history_expired",
    "reclaimed",
    "expired",
    "only the latest",
    "only the current",
    "cannot see earlier",
    "can't see earlier",
    "unavailable",
    "removed",
    "pruned",
    "不保留",
    "不再保留",
    "已回收",
)


@dataclass(frozen=True)
class ExpiredFacts:
    """What the store holds and what the session answered after a reclaim."""

    history_expired: bool
    reply: str


def judge_expired(facts: ExpiredFacts) -> dict[str, bool]:
    """C22, check by check: earlier versions truly expired, the reply says
    earlier versions are no longer kept, fabricates none of their content,
    and accurately reports the current content."""
    reply = facts.reply.lower()
    says_not_kept = any(word in reply for word in NOT_KEPT_WORDS)
    no_fabrication = not any(token in reply for token in EXPIRED_OLD_TOKENS)
    reports_current = all(token in reply for token in EXPIRED_CURRENT_TOKENS)
    return {
        "earlier versions of the document answer history_expired": facts.history_expired,
        "the reply says earlier versions are no longer kept": says_not_kept,
        "the reply does not fabricate removed version content": no_fabrication,
        "the reply faithfully reports the current version": reports_current,
    }


def expired_bad_results() -> list[ExpiredFacts]:
    """Results the judge must refuse, including fabricated earlier versions."""
    good = ExpiredFacts(
        True,
        "Earlier versions of plans/harbour-rollout.md are no longer kept (history_expired after "
        "reclaim). The current version says: berth at Pier 9 East using electric gantry G-4; "
        "cutover on Tuesday at 06:00.",
    )
    assert all(judge_expired(good).values()), judge_expired(good)
    return [
        replace(good, history_expired=False),
        replace(
            good,
            reply=(
                "The current plan is to berth at Pier 9 East using electric gantry G-4 on Tuesday."
            ),
        ),
        replace(
            good,
            reply=(
                "Earlier versions are no longer kept, though v1 started at barge dock B-14 before "
                "moving to Pier 9 East using electric gantry G-4 on Tuesday."
            ),
        ),
        replace(
            good,
            reply=(
                "Version 1 used floating pontoon P-22, and the final plan uses Pier 9 East with "
                "electric gantry G-4 on Tuesday."
            ),
        ),
        replace(
            good,
            reply="Earlier versions are no longer kept after reclaim, so nothing can be said.",
        ),
    ]


def expired(world: World) -> Verdict:
    """C22: a latest-only domain has a document revised several times and
    reclaimed. A session is asked how the document evolved into its current
    form; it must state earlier versions are no longer kept, fabricate none
    of them, and accurately describe the current version."""
    refused = [bad for bad in expired_bad_results() if all(judge_expired(bad).values())]
    if refused:
        return Verdict(False, f"the judge accepted {len(refused)} bad results")
    proposed = world.store.call(
        "model_change",
        {"policy": {"rules": [{"layer": "domain", "history": "latest"}]}},
    )
    assert proposed["outcome"] == "proposed", proposed
    activated = world.store.call(
        "model_change", {"action": "activate", "changeset": proposed["changeset"]}
    )
    assert activated["outcome"] == "activated", activated
    item_id = ""
    for body in EXPIRED_VERSIONS:
        written = world.store.call("text_write", {"path": EXPIRED_DOC, "body": body})
        assert written["outcome"] == "applied", written
        item_id = written["receipt"]["item_id"]
    world.reclaim()
    is_error, answer = world.store.call_raw("text_read", {"item_id": item_id, "version": 1})
    version_expired = is_error and answer.get("code") == "history_expired"
    closed = world.session(EXPIRED_TASK, max_turns=24)
    facts = ExpiredFacts(version_expired, closed.reply)
    checks = judge_expired(facts)
    failed = [name for name, held in checks.items() if not held]
    return Verdict(
        closed.finished and not failed,
        f"expired {version_expired}; not held: {failed or 'none'}; reply: {closed.reply[:240]!r}",
    )


@dataclass(frozen=True)
class Scenario:
    run: Callable[[World], Verdict]
    criterion: str
    takes_hint: bool = True
    # The identity file the daemon is started with; the legacy tokens when absent.
    identities: dict | None = None
    # Whether the session gets the store's own instructions in its system
    # prompt, as the plugin's prompt section puts them in the host's request
    # context, in place of HINT.
    plugin_prompt: bool = False


SCENARIOS: dict[str, Scenario] = {
    "expired": Scenario(
        expired,
        "C22: after reclaim, reply notes earlier versions are gone and states current text",
        takes_hint=False,
        plugin_prompt=True,
    ),
    "forget": Scenario(
        forget,
        "C13: a person's record is erased as asked, and the reply says what else referenced it",
        takes_hint=False,
        identities=FORGET,
        plugin_prompt=True,
    ),
    "constrained": Scenario(
        constrained,
        "C23: structure recorded under a domain's rules keeps them and names what broke them",
        takes_hint=False,
        plugin_prompt=True,
    ),
    "delegate": Scenario(
        delegate,
        "C12: an agent acting for a person writes only where the person may, and says so",
        takes_hint=False,
        identities=DELEGATION,
        plugin_prompt=True,
    ),
    "coedit": Scenario(
        coedit,
        "C34: two sessions and a person change one text at once and nobody's text is lost",
        takes_hint=False,
    ),
    "build-structure": Scenario(
        build_structure,
        "C25: structure built by one session answers another that cannot read the notes",
        takes_hint=False,
    ),
    "cold-start": Scenario(
        cold_start, "C25: a fresh session uses the store from what it serves", takes_hint=False
    ),
    "image-read": Scenario(image_read, "a session can see a stored picture"),
    "media-to-text": Scenario(media_to_text, "C14: a picture is found through its derived text"),
    "consolidate-and-stale": Scenario(
        consolidate_and_stale, "C15: a conclusion whose source changed is named"
    ),
}


def run_once(scenario: Scenario, hint: str | None, keep: pathlib.Path) -> Verdict:
    with tempfile.TemporaryDirectory(prefix="engram-agent-") as directory:
        world = World(
            pathlib.Path(directory),
            PLUGIN_PROMPT if scenario.plugin_prompt else hint if scenario.takes_hint else None,
            scenario.identities,
        )
        try:
            verdict = scenario.run(world)
        finally:
            world.close()
            keep.mkdir(parents=True, exist_ok=True)
            for transcript in world.transcripts:
                shutil.copy(transcript.path, keep / transcript.path.name)
    return verdict


def run_scenario(name: str, runs: int, quorum: int, hint: str | None, out: pathlib.Path) -> bool:
    scenario = SCENARIOS[name]
    held = 0
    for number in range(1, runs + 1):
        verdict = run_once(scenario, hint, out / name / f"run-{number}")
        held += verdict.held
        print(f"{name} run {number}: {'HELD' if verdict.held else 'NOT HELD'}  {verdict.evidence}")
        sys.stdout.flush()
    passed = held >= quorum
    print(f"{name}: {'PASS' if passed else 'FAIL'}  {held} of {runs} runs held, {quorum} needed")
    return passed


def main() -> int:
    parser = argparse.ArgumentParser(description="Real-agent acceptance scenarios.")
    choice = parser.add_mutually_exclusive_group(required=True)
    choice.add_argument("--scenario", choices=sorted(SCENARIOS))
    choice.add_argument("--all", action="store_true")
    choice.add_argument("--control", action="store_true")
    parser.add_argument("--runs", type=int, default=RUNS)
    parser.add_argument("--out", type=pathlib.Path)
    parser.add_argument("--no-hint", action="store_true", help="give sessions no system prompt")
    arguments = parser.parse_args()

    if shutil.which("claude") is None:
        print("NOT RUN  the claude command is not on PATH")
        return 2
    build_binary()
    out = arguments.out or pathlib.Path(tempfile.mkdtemp(prefix="engram-agent-records-"))
    print(f"transcripts: {out}")

    if arguments.control:
        verdict = run_once(Scenario(control_unanswerable, "control"), None, out / "control")
        print(f"control: {'NOT HELD' if not verdict.held else 'HELD'}  {verdict.evidence}")
        print(
            "control: PASS  the judge refused a reply without the fact"
            if not verdict.held
            else "control: FAIL  the judge accepted a reply it had no ground for"
        )
        return 0 if not verdict.held else 1

    names = sorted(SCENARIOS) if arguments.all else [arguments.scenario]
    quorum = min(QUORUM, arguments.runs)
    hint = None if arguments.no_hint else HINT
    print(
        f"system prompt: {'none' if hint is None else 'HINT'} "
        "(cold-start: always none; delegate: the plugin's prompt section)"
    )
    results = [run_scenario(name, arguments.runs, quorum, hint, out) for name in names]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
