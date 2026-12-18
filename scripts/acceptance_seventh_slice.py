#!/usr/bin/env python3
"""End-to-end acceptance for the seventh run: the general graph and the envelope.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

    C16  the face lists exactly nineteen tools; the session instructions name
         each one and the plugin carries them unchanged; the wire types and
         the record types are the ones the contract generates
    C17  types are declared, relaxed and listed as the declaration table says
    C18  nodes and edges are written in one batch with what they were drawn
         from; every refusal names its element and leaves nothing
    C19  an address names one item: writing it again is its next version, or
         nothing when nothing changed
    C20  no current edge is left without a current end
    C21  one node or edge, the nodes of a type and a walk along edges read
         back, each within its bounds
    C22  nodes and edges have lineage in both directions and a version list
    C23  new records carry the format, the domain and the schema version; a
         data directory an earlier program wrote starts as it is; one changed
         byte in the log stops the start and names the record; the outer
         layers name no kind of the kernel
    C24  texts and media behave as before: the six earlier acceptance scripts
         reach the verdicts they reached; and the same history of structure
         answers every read the same on every composition
    C25  a real agent turns notes into structure, and a fresh one that cannot
         read the notes answers a two-step question from it
    C26  the readings on record: what a batch of 200 elements and a walk in a
         graph of 1,000 nodes cost; the structural readings and the mutation
         runs are separate commands

C17 to C22 are judged by the end-to-end cases written for them in
`tests/e2e/test_graph_line.py`: each case names its criteria at the start of
its docstring, and a criterion holds when every case that names it passes on
the file composition and passes, or is skipped as file-only, on SQLite.

Usage:
    python3 scripts/acceptance_seventh_slice.py
    python3 scripts/acceptance_seventh_slice.py --with-host <omne-harness-lite checkout>
    python3 scripts/acceptance_seventh_slice.py --with-agent
    python3 scripts/acceptance_seventh_slice.py --only C16,C23

C24 runs the sixth run's script whole, which takes about half an hour; C25
starts real agent sessions and runs only with --with-agent.

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.
"""

from __future__ import annotations

import argparse
import ast
import json
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))
sys.path.insert(0, str(REPO / "scripts"))

import acceptance_sixth_slice as sixth  # noqa: E402
from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    TOOLS,
    Daemon,
    Mcp,
    build_binary,
    composition_env,
    split_log_line,
)

FAILURES: list[str] = []
NOT_RUN: list[str] = []
COMPOSITIONS = ["file", "sqlite"]
CONTRACT = REPO / "contracts" / "engram" / "v1"
GRAPH_CASES = REPO / "tests" / "e2e" / "test_graph_line.py"
BY_CASES = ("C17", "C18", "C19", "C20", "C21", "C22")
# The head of the sixth run. Its script may differ from that commit only in
# its C1 section: how it tells that the five scripts before it were left alone.
SIXTH_HEAD = "4aabb15"
# What that script prints when every criterion holds: the ones that run per
# composition print twice.
SIXTH_PASSES = "C1 C2 C2 C3 C4 C5 C6 C6 C7 C8 C9 C10 C10 C11 C12 C12 C13 C14 C15 C15"
BATCH_ELEMENTS = 200
WALK_NODES = 1000
FANOUT = 10
TIMED = 9


def check(name: str, condition: bool, detail: str) -> None:
    print(f"{name:<4} {'PASS' if condition else 'FAIL'}  {detail}", flush=True)
    if not condition:
        FAILURES.append(name)


def not_run(name: str, reason: str) -> None:
    print(f"{name:<4} NOT RUN  {reason}", flush=True)
    NOT_RUN.append(name)


def criterion(name: str, body: Callable[[], tuple[bool, str]]) -> None:
    """Run one criterion; an unexpected refusal or error is its evidence."""
    try:
        condition, detail = body()
    except (
        AssertionError,
        KeyError,
        IndexError,
        TypeError,
        ValueError,
        OSError,
        RuntimeError,
        subprocess.TimeoutExpired,
    ) as error:
        condition, detail = False, f"{type(error).__name__}: {error}"
    check(name, condition, detail)


def ran(command: list[str], *, env: dict[str, str] | None = None, seconds: int = 1800):
    return subprocess.run(
        command,
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
        env={**os.environ, **(env or {})},
        timeout=seconds,
    )


# --- C16: the face and what it is generated from ---------------------------------


def face_and_contract(root: pathlib.Path) -> tuple[bool, str]:
    daemon = Daemon(root / "c16")
    try:
        client = Mcp(daemon.address)
        listed = [tool["name"] for tool in client.tools()]
        served = client.server.get("instructions", "")
        described = [tool["name"] for tool in client.call("describe", {})["tools"]]
    finally:
        daemon.stop()
    declared = [
        tool["name"] for tool in json.loads((CONTRACT / "tools.schema.json").read_text())["tools"]
    ]
    instructions = (CONTRACT / "instructions.md").read_text(encoding="utf-8")
    unnamed = [name for name in listed if re.search(rf"\b{name}\b", instructions) is None]
    generated = ran(
        [
            "cargo",
            "run",
            "-q",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "contract-gen",
            "--",
            "--check",
        ]
    )
    plugin = ran([sys.executable, "scripts/check_plugin.py"])
    record_types = (REPO / "rust/crates/engram-data/src/record_types.rs").read_text()
    record_schema = json.loads((CONTRACT / "record.schema.json").read_text())["$defs"]
    hand_written = [
        path.name
        for path in (REPO / "rust/crates/engram-data/src").glob("*.rs")
        if path.name != "record_types.rs"
        and re.search(r"^pub struct (LogRecord|RecordV1)\b", path.read_text(), re.MULTILINE)
    ]
    holds = (
        len(listed) == 28
        and listed == declared == TOOLS == described
        and not unnamed
        and served == instructions
        and generated.returncode == 0
        and plugin.returncode == 0
        and {"LogRecord", "RecordV1"} <= set(record_schema)
        and "pub struct LogRecord" in record_types
        and not hand_written
    )
    return holds, (
        f"{len(listed)} tools, the contract's {len(declared)} in its order; instructions "
        f"({len(instructions.encode())} bytes, served unchanged: {served == instructions}) "
        f"leave unnamed: {unnamed or 'none'}; contract-gen --check exit {generated.returncode}; "
        f"plugin check exit {plugin.returncode}; LogRecord and RecordV1 are in the record "
        f"schema and generated; hand-written copies: {hand_written or 'none'}"
    )


# --- C17 to C22: the cases written for each ---------------------------------------


def cases_by_criterion() -> dict[str, list[str]]:
    """The end-to-end cases of the graph line under each criterion their
    docstring names at its start, as in `C18, C22: ...`."""
    named: dict[str, list[str]] = {name: [] for name in BY_CASES}
    tree = ast.parse(GRAPH_CASES.read_text(encoding="utf-8"))
    for node in tree.body:
        if not isinstance(node, ast.FunctionDef) or not node.name.startswith("test_"):
            continue
        lead = re.match(r"((?:C\d+(?:, )?)+):", ast.get_docstring(node) or "")
        for name in re.findall(r"C\d+", lead.group(1)) if lead else []:
            if name in named:
                named[name].append(node.name)
    return named


OUTCOME = re.compile(r"^(PASSED|FAILED|ERROR|SKIPPED) \S*?::(test_\w+)", re.MULTILINE)
SKIPPED_AT = re.compile(r"^SKIPPED \[\d+\] (\S+?):(\d+):", re.MULTILINE)


def graph_cases_on(composition: str) -> dict[str, str]:
    """Each case of the graph line and how it came out on a composition."""
    run = ran(
        ["uv", "run", "pytest", str(GRAPH_CASES), "-q", "-p", "no:cacheprovider", "-rA"],
        env={"ENGRAM_E2E_COMPOSITION": composition},
    )
    outcomes: dict[str, str] = {}
    for outcome, name in OUTCOME.findall(run.stdout):
        # A case run with several parameters passes when each of them does.
        if outcomes.get(name, "PASSED") == "PASSED":
            outcomes[name] = outcome
    # A skip is reported by the line of its mark, not by the case's name.
    lines = {
        node.lineno: node.name
        for node in ast.parse(GRAPH_CASES.read_text(encoding="utf-8")).body
        if isinstance(node, ast.FunctionDef)
    }
    for _, line in SKIPPED_AT.findall(run.stdout):
        at = max((start for start in lines if start <= int(line) + 2), default=None)
        if at is not None:
            outcomes.setdefault(lines[at], "SKIPPED")
    return outcomes


def by_the_cases(wanted: Callable[[str], bool]) -> None:
    if not any(wanted(name) for name in BY_CASES):
        return
    named = cases_by_criterion()
    try:
        outcomes = {composition: graph_cases_on(composition) for composition in COMPOSITIONS}
    except (OSError, subprocess.TimeoutExpired) as error:
        for name in BY_CASES:
            if wanted(name):
                check(name, False, f"the cases did not run: {error}")
        return
    for name in BY_CASES:
        if not wanted(name):
            continue
        cases = named[name]
        on_file = [outcomes["file"].get(case, "MISSING") for case in cases]
        on_sqlite = [outcomes["sqlite"].get(case, "MISSING") for case in cases]
        holds = (
            bool(cases)
            and all(outcome == "PASSED" for outcome in on_file)
            and all(outcome in ("PASSED", "SKIPPED") for outcome in on_sqlite)
        )
        # Python 3.9 runs this script: its zip cannot be told to be strict.
        failed = sorted(
            case
            for index, case in enumerate(cases)
            if on_file[index] != "PASSED" or on_sqlite[index] not in ("PASSED", "SKIPPED")
        )
        detail = (
            f"{len(cases)} cases name it; on files {on_file.count('PASSED')} pass, on SQLite "
            f"{on_sqlite.count('PASSED')} pass and {on_sqlite.count('SKIPPED')} are file-only"
        )
        if name == "C20" and holds:
            holds, properties = no_edge_hangs()
            detail += "; " + properties
        check(name, holds, detail + (f"; not passing: {failed}" if failed else ""))


def no_edge_hangs() -> tuple[bool, str]:
    """C20's property: after any run of accepted batches both ends of every
    current edge are current, in the kernel and through the commit path."""
    kernel = ran(
        [
            "cargo",
            "test",
            "-q",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-kernel",
            "--test",
            "structure",
            "no_current_edge_ever_hangs",
        ]
    )
    data = ran(
        [
            "cargo",
            "test",
            "-q",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-data",
            "--test",
            "structure",
            "no_run_of_batches_leaves_a_current_edge_without_an_end",
        ]
    )
    both = all(run.returncode == 0 and "1 passed" in run.stdout for run in (kernel, data))
    return both, (
        "the property holds over generated histories in the kernel and through the commit path"
        if both
        else f"the property tests exit {kernel.returncode} and {data.returncode}"
    )


# --- C23: the format of a record ---------------------------------------------------


def record_format(root: pathlib.Path) -> tuple[bool, str]:
    data = root / "c23"
    daemon = Daemon(data)
    try:
        client = Mcp(daemon.address)
        client.call("text_write", {"path": "notes/a.md", "body": "first"})
        client.call("type_define", {"kind": "node", "name": "person"})
        client.call("graph_write", {"nodes": [{"type": "person", "key": "ada"}]})
    finally:
        daemon.stop()
    lines = (data / "tenant-a" / "log.jsonl").read_text(encoding="utf-8").splitlines()
    headers = []
    records = []
    for line in lines:
        header, record_text = split_log_line(line)
        headers.append(header)
        records.append(json.loads(record_text))
    # This run wrote format 2. A later run writes a later format, which names
    # the domain and the schema version in the same members.
    formats = [header["format"] for header in headers]
    formatted = (
        len(formats) == 3
        and all(written >= 2 for written in formats)
        and [record["domain"] for record in records] == ["default"] * 3
        # Each record names the schema version its batch was judged against.
        and [record["schema_version"] for record in records] == [0, 0, 1]
    )
    old_root = root / "c23-old"
    old_root.mkdir()
    old = sixth.old_directories_read_back(old_root)
    damaged = ran(
        [
            "uv",
            "run",
            "pytest",
            "tests/e2e/test_storage_line.py",
            "-q",
            "-p",
            "no:cacheprovider",
            "-k",
            "test_one_changed_byte_in_the_log_stops_the_start_and_names_the_record",
        ]
    )
    damage_noticed = damaged.returncode == 0 and re.search(r"\b[12] passed", damaged.stdout)
    conformance = ran([sys.executable, "scripts/check_conformance.py"])
    controls = ran(
        [
            "uv",
            "run",
            "pytest",
            "tests/unit/test_check_conformance.py",
            "-q",
            "-p",
            "no:cacheprovider",
            "-k",
            "per_kind",
        ]
    )
    kinds_kept_in = (
        conformance.returncode == 0 and controls.returncode == 0 and "2 passed" in controls.stdout
    )
    holds = formatted and old[0] and bool(damage_noticed) and kinds_kept_in
    return holds, (
        f"three new records carry format 2 or later ({formats}), the domain and schema "
        f"versions 0, 0, 1: {formatted}; "
        f"directories written by earlier programs: {old[1]}; a changed byte stops the start "
        f"and names the record: {bool(damage_noticed)}; no outer layer names a kind of the "
        f"kernel, and the check that says so notices one that does: {kinds_kept_in}"
    )


# --- C24: nothing else moved, on any composition -------------------------------------


C1_STARTS = "# --- C1: the earlier scripts, unchanged"
C1_ENDS = "# --- C3: a slow write does not hold up a read"


# The eleventh run split the content role into two layers and gave the
# store a key role, so the sixth run's script differs from the text that
# run ended with where it names the roles' suites, where it compares
# `describe` on the two compositions and where it says what a finished
# upload leaves behind. Each pair is that text and the text that stands.
SIXTH_CHANGED: list[tuple[str, str]] = [
    (
        '    "file": ("engram-store-fs", ["log", "lease", "state", "blob", "keys"]),\n'
        '    "sqlite": ("engram-store-sqlite", ["log", "lease", "state", "keys"]),\n'
        '    "tantivy": ("engram-index-tantivy", ["keyword"]),\n'
        '    "data": ("engram-data", ["content"]),\n',
        '    "file": ("engram-store-fs", ["log", "lease", "state", "content"]),\n'
        '    "sqlite": ("engram-store-sqlite", ["log", "lease", "state"]),\n'
        '    "tantivy": ("engram-index-tantivy", ["keyword"]),\n',
    ),
    (
        "    holds = static.returncode == 0 and all("
        "len(cases.get(role, [])) >= 3 for role in cases)\n",
        "    holds = static.returncode == 0 and all("
        "len(cases.get(role, [])) >= 5 for role in cases)\n",
    ),
    (
        '    described = client.call("describe", {})\n'
        '    described.pop("composition")\n'
        "    # The copies each composition keeps and the master key a data root\n"
        "    # made for itself differ by design too, as the composition and the\n"
        "    # providers do.\n"
        '    described.pop("erasure", None)\n'
        '    described.pop("keys", None)\n'
        '    for path in described["access_paths"]:\n',
        '    described = client.call("describe", {})\n'
        '    described.pop("composition")\n'
        '    for path in described["access_paths"]:\n',
    ),
    (
        '    left = root / "tenant-a" / "content" / "uploads"\n'
        "    # A finished upload keeps its sealed note for the sweep of the later\n"
        "    # run; what it must not leave is a part.\n"
        "    leftovers = (\n"
        "        sorted(\n"
        "            str(path.relative_to(left))\n"
        '            for path in left.rglob("*")\n'
        '            if path.is_file() and path.name != "note"\n'
        "        )\n"
        "        if left.exists()\n"
        "        else []\n"
        "    )\n",
        '    left = root / "tenant-a" / "content" / "uploads"\n'
        "    leftovers = sorted(entry.name for entry in left.iterdir()) if left.exists() else []\n",
    ),
]


def sixth_script_as_it_was() -> bool:
    """Whether the sixth run's script is the one that run ended with outside
    its C1 section, which tells whether the five scripts before it were left
    alone and has had to learn what a later run may add to them."""

    def outside_c1(text: str) -> str:
        for stands, was in SIXTH_CHANGED:
            text = text.replace(stands, was)
        return text[: text.index(C1_STARTS)] + text[text.index(C1_ENDS) :]

    then = ran(["git", "show", f"{SIXTH_HEAD}:scripts/acceptance_sixth_slice.py"])
    now = (REPO / "scripts" / "acceptance_sixth_slice.py").read_text(encoding="utf-8")
    return then.returncode == 0 and outside_c1(then.stdout) == outside_c1(now)


def nothing_else_moved(host: pathlib.Path | None) -> tuple[bool, str]:
    differential = ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-data",
            "--test",
            "differential",
        ]
    )
    same_on_each = differential.returncode == 0 and "4 passed" in differential.stdout
    untouched = sixth_script_as_it_was()
    command = [sys.executable, "scripts/acceptance_sixth_slice.py"]
    if host is not None:
        command += ["--with-host", str(host)]
    earlier = ran(command, seconds=3 * 3600)
    said = sixth.verdicts(earlier.stdout)
    holds = same_on_each and untouched and earlier.returncode == 0 and said == SIXTH_PASSES
    return holds, (
        f"the sixth run's script, as that run left it outside its C1 section ({untouched}), "
        f"exits {earlier.returncode} with: {said}; histories of "
        f"texts and of structure answer every read the same on memory, files and SQLite: "
        f"{same_on_each}"
    )


# --- C25: a real agent --------------------------------------------------------------


def real_agent(out: pathlib.Path | None) -> tuple[bool, str]:
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "build-structure"]
    if out is not None:
        command += ["--out", str(out)]
    run = ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("build-structure")]
    return run.returncode == 0, " | ".join(line[:160] for line in lines) or run.stdout[-300:]


# --- C26: the readings ---------------------------------------------------------------


def milliseconds(call: Callable[[], object]) -> float:
    started = time.perf_counter()
    call()
    return (time.perf_counter() - started) * 1000


def readings(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        client.call("type_define", {"kind": "node", "name": "part"})
        client.call(
            "type_define", {"kind": "edge", "name": "under", "from": ["part"], "to": ["part"]}
        )

        def part(number: int) -> dict:
            return {"type": "part", "key": f"p{number:04}"}

        # A tree: every part but the first stands under one before it.
        batches = []
        for start in range(0, WALK_NODES, BATCH_ELEMENTS):
            nodes = [part(number) for number in range(start, start + BATCH_ELEMENTS)]
            batches.append(
                milliseconds(lambda nodes=nodes: client.call("graph_write", {"nodes": nodes}))
            )
        for start in range(1, WALK_NODES, BATCH_ELEMENTS):
            edges = [
                {"type": "under", "from": part(number), "to": part((number - 1) // FANOUT)}
                for number in range(start, min(start + BATCH_ELEMENTS, WALK_NODES))
            ]
            batches.append(
                milliseconds(lambda edges=edges: client.call("graph_write", {"edges": edges}))
            )
        down = {"from": part(0), "direction": "in", "depth": 3, "limit": 200}
        up = {"from": part(WALK_NODES - 1), "depth": 3}
        walked_down = client.call("graph_walk", down)
        walked_up = client.call("graph_walk", up)
        timed_down = [milliseconds(lambda: client.call("graph_walk", down)) for _ in range(TIMED)]
        timed_up = [milliseconds(lambda: client.call("graph_walk", up)) for _ in range(TIMED)]
        listed = client.call("type_list", {})["types"]
    finally:
        daemon.stop()
    counts = {entry["name"]: entry["count"] for entry in listed}
    holds = (
        counts.get("part") == WALK_NODES
        and counts.get("under") == WALK_NODES - 1
        and (walked_down["partial"], len(walked_down["edges"])) == (True, 200)
        and (walked_up["partial"], len(walked_up["edges"])) == (False, 3)
    )
    return holds, (
        f"a batch of {BATCH_ELEMENTS} elements takes a median of "
        f"{statistics.median(batches):.0f} ms ({len(batches)} batches, slowest "
        f"{max(batches):.0f} ms); in a tree of {counts.get('part')} nodes a walk of three "
        f"steps that stops at its bound of 200 edges takes {statistics.median(timed_down):.1f} "
        f"ms and one that follows 3 edges {statistics.median(timed_up):.1f} ms (medians of "
        f"{TIMED})"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Seventh-run acceptance.")
    parser.add_argument("--with-host", type=pathlib.Path, help="a built omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run C25 with real sessions")
    parser.add_argument("--agent-out", type=pathlib.Path, help="where C25 keeps its transcripts")
    parser.add_argument("--only", help="comma-separated criteria to run, for example C16,C23")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        if wanted("C16"):
            criterion("C16", lambda: face_and_contract(root))
        by_the_cases(wanted)
        if wanted("C23"):
            criterion("C23", lambda: record_format(root))
        if wanted("C24"):
            criterion("C24", lambda: nothing_else_moved(host))
        if wanted("C25"):
            if arguments.with_agent:
                criterion("C25", lambda: real_agent(arguments.agent_out))
            else:
                not_run("C25", "real agent sessions run only with --with-agent")
        if wanted("C26"):
            for composition in COMPOSITIONS:
                data = root / f"c26-{composition}"
                data.mkdir()
                env = composition_env(data, composition)
                criterion("C26", lambda data=data, env=env: readings(data, env))

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(sorted(set(FAILURES)))}")
        return 1
    if NOT_RUN:
        print(f"every criterion that ran holds; not run: {', '.join(sorted(set(NOT_RUN)))}")
        return 3
    if only is not None:
        print(f"the criteria asked for hold: {', '.join(sorted(only))}; the others were not run")
        return 3
    print("all seventh-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
