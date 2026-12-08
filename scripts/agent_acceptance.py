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
    python3 scripts/agent_acceptance.py --all
    python3 scripts/agent_acceptance.py --control
    python3 scripts/agent_acceptance.py --scenario image-read --runs 1 --out <dir>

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
import secrets
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from collections.abc import Callable, Sequence
from dataclasses import dataclass

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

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

    def __init__(self, root: pathlib.Path, hint: str | None):
        self.root = root
        self.hint = hint
        self.daemon = Daemon(root / "data")
        self.store = Mcp(self.daemon.address, TOKEN)
        self.transcripts: list[Transcript] = []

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

    def session(self, task: str, *, tools: Sequence[str] = (), max_turns: int = 24) -> Transcript:
        """Give a fresh session the task; it sees the engram tools plus the ones named."""
        number = len(self.transcripts) + 1
        workdir = self.root / f"session-{number}"
        workdir.mkdir()
        config = self.root / "mcp.json"
        server = {
            "type": "http",
            "url": f"http://{self.daemon.address}/mcp",
            "headers": {"Authorization": f"Bearer {TOKEN}"},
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
            ",".join(tool for tool in BUILTIN_TOOLS if tool not in tools),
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
        with record.open("w", encoding="utf-8") as output:
            try:
                subprocess.run(
                    command,
                    cwd=workdir,
                    stdin=subprocess.DEVNULL,
                    stdout=output,
                    stderr=subprocess.STDOUT,
                    env={**os.environ, "ENGRAM_TOKEN": TOKEN},
                    timeout=SESSION_SECONDS,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                output.write(json.dumps({"type": "result", "is_error": True, "result": ""}) + "\n")
        transcript = read_transcript(record)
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


@dataclass(frozen=True)
class Scenario:
    run: Callable[[World], Verdict]
    criterion: str


SCENARIOS: dict[str, Scenario] = {
    "image-read": Scenario(image_read, "a session can see a stored picture"),
}


def run_once(scenario: Scenario, hint: str | None, keep: pathlib.Path) -> Verdict:
    with tempfile.TemporaryDirectory(prefix="engram-agent-") as directory:
        world = World(pathlib.Path(directory), hint)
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
    results = [run_scenario(name, arguments.runs, quorum, None, out) for name in names]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
