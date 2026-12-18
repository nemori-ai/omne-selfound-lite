#!/usr/bin/env python3
"""End-to-end acceptance for the eighth run: range edits and the change feed.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

    C27  text_edit changes parts of a text named by old text, by a byte
         range or by an insert point; every refusal has its name and leaves
         the item and the log as they were
    C28  two writers change different parts of one text at once and every
         one of twelve edits lands at its first call; the later of two edits
         of one part is told which edit met which version
    C29  a 40-byte change to a 100 KB text grows the log by under 1 KiB;
         after 200 changes every version reads back as it was; no version
         stands further from a whole copy than declared; new records are
         format 3
    C30  the change feed tells every kind of change in log order, page by
         page with nothing repeated or missed, and can wait for one
    C31  a byte range of one version is located in a later one with one of
         four answers; a citation of a range stays current until its range
         is changed
    C32  a versioned write that names its item is refused when another item
         has taken the path, even at the same version number
    C33  range edits lose nothing and ranges are carried truthfully: the
         property tests hold, and eight deliberate breaks of the position
         arithmetic each turn a test red
    C34  two real agent sessions and a scripted person change one text at
         once and nobody's text is lost
    C35  the face lists exactly twenty-two tools and the instructions name
         each; the seventh run's script reaches the verdicts it reached; a
         history of edits answers every read the same on every composition

C27, C30, C31 and C32 are judged by the end-to-end cases written for them in
`tests/e2e/test_edit_line.py`: each case names its criteria at the start of
its docstring, and a criterion holds when every case that names it passes on
the file composition and passes, or is skipped as file-only, on SQLite.

Usage:
    python3 scripts/acceptance_eighth_slice.py
    python3 scripts/acceptance_eighth_slice.py --with-host <omne-harness-lite checkout>
    python3 scripts/acceptance_eighth_slice.py --with-agent
    python3 scripts/acceptance_eighth_slice.py --only C28,C29

C33 changes one source file of the kernel eight times and puts it back each
time; run it on a tree with nothing uncommitted in that file. C34 starts
real agent sessions and runs only with --with-agent. C35 runs the seventh
run's script whole, which runs the six before it: allow an hour.

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.
"""

from __future__ import annotations

import argparse
import ast
import pathlib
import re
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))
sys.path.insert(0, str(REPO / "scripts"))

import acceptance_seventh_slice as seventh  # noqa: E402
from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    Daemon,
    Mcp,
    build_binary,
    composition_env,
    opened_records,
    split_log_line,
)

check = seventh.check
not_run = seventh.not_run
criterion = seventh.criterion
ran = seventh.ran
FAILURES = seventh.FAILURES
NOT_RUN = seventh.NOT_RUN
COMPOSITIONS = seventh.COMPOSITIONS
EDIT_CASES = REPO / "tests" / "e2e" / "test_edit_line.py"
BY_CASES = ("C27", "C30", "C31", "C32")
# The head of the seventh run. Its script may differ from that commit only in
# the tool count and in its C23 section, which says what format a new record
# has and has had to learn that a later run writes a later one.
SEVENTH_HEAD = "3b73e85"
C23_STARTS = "# --- C23: the format of a record"
C23_ENDS = "# --- C24: nothing else moved"
TOOL_COUNT = re.compile(r"len\(listed\) == \d+")
# What that script prints when every criterion holds; C25 needs real agent
# sessions and C26 prints once per composition.
SEVENTH_PASSES = "C16 C17 C18 C19 C20 C21 C22 C23 C24 {c25} C26 C26"
WRITES_EACH = 6
THINKING_SECONDS = 0.5
BIG_BYTES = 100_000
SMALL_CHANGES = 200
KIB = 1024
LINE = "the quick brown fox jumps over the lazy dog, again and again.\n"
KERNEL_EDIT = "rust/crates/engram-kernel/src/edit.rs"
# The eight ways the position arithmetic can be wrong that the kernel's
# tests are written to notice: (what is broken, the text, what replaces it).
BREAKS = [
    (
        "a change that ends at a span's start is not counted as in front of it",
        "        if hunk_end <= span.start {",
        "        if hunk_end < span.start {",
    ),
    (
        "a change that starts at a span's end is counted as touching it",
        "        } else if hunk.start < span.end {",
        "        } else if hunk.start <= span.end {",
    ),
    (
        "a change across a span is skipped instead of refused",
        "        } else if hunk.start < span.end {\n"
        "            return Carried::Touched;\n"
        "        }",
        "        }",
    ),
    (
        "the shift counts only what a change added",
        "            removed = removed.saturating_add(hunk.old);",
        "            removed = removed.saturating_add(0);",
    ),
    (
        "placing stops one version early",
        "            for step in later {",
        "            for step in &later[..later.len().saturating_sub(1)] {",
    ),
    (
        "a cut may fall inside a character",
        "    while !old.is_char_boundary(prefix) {\n        prefix -= 1;\n    }",
        "",
    ),
    (
        "two inserts at one point are well formed",
        "            if edit.span.start < last.end || both_insert_here {",
        "            let _ = both_insert_here;\n            if edit.span.start < last.end {",
    ),
    (
        "a splice reports what it added as what it removed",
        "            old: edit.span.end - edit.span.start,",
        "            old: wire(edit.text.len()),",
    ),
]


def without_index(root: pathlib.Path, composition: str) -> dict:
    """The environment of a daemon on a composition with no keyword index:
    these criteria are about the log, and indexing a large text again at
    every change only makes them slow."""
    return composition_env(root, composition, keyword_index=False) or {
        "ENGRAM_KEYWORD_INDEX": "off"
    }


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def edit(client: Mcp, item_id: str, based_on: int, edits: list) -> dict:
    return client.call("text_edit", {"item_id": item_id, "based_on": based_on, "edits": edits})


# --- C27, C30, C31, C32: the cases written for each ---------------------------------


def cases_by_criterion() -> dict:
    """The end-to-end cases of the edit line under each criterion their
    docstring names at its start, as in `C27, C33: ...`."""
    named: dict = {name: [] for name in BY_CASES}
    tree = ast.parse(EDIT_CASES.read_text(encoding="utf-8"))
    for node in tree.body:
        if not isinstance(node, ast.FunctionDef) or not node.name.startswith("test_"):
            continue
        lead = re.match(r"((?:C\d+(?:, )?)+):", ast.get_docstring(node) or "")
        for name in re.findall(r"C\d+", lead.group(1)) if lead else []:
            if name in named:
                named[name].append(node.name)
    return named


def edit_cases_on(composition: str) -> dict:
    """Each case of the edit line and how it came out on a composition."""
    run = ran(
        ["uv", "run", "pytest", str(EDIT_CASES), "-q", "-p", "no:cacheprovider", "-rA"],
        env={"ENGRAM_E2E_COMPOSITION": composition},
    )
    outcomes: dict = {}
    for outcome, name in seventh.OUTCOME.findall(run.stdout):
        if outcomes.get(name, "PASSED") == "PASSED":
            outcomes[name] = outcome
    # A skip is reported by the line of its mark, not by the case's name.
    lines = {
        node.lineno: node.name
        for node in ast.parse(EDIT_CASES.read_text(encoding="utf-8")).body
        if isinstance(node, ast.FunctionDef)
    }
    for _, line in seventh.SKIPPED_AT.findall(run.stdout):
        at = max((start for start in lines if start <= int(line) + 2), default=None)
        if at is not None:
            outcomes.setdefault(lines[at], "SKIPPED")
    return outcomes


def by_the_cases(wanted: Callable[[str], bool]) -> None:
    if not any(wanted(name) for name in BY_CASES):
        return
    named = cases_by_criterion()
    try:
        outcomes = {composition: edit_cases_on(composition) for composition in COMPOSITIONS}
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
        failed = sorted(
            case
            for index, case in enumerate(cases)
            if on_file[index] != "PASSED" or on_sqlite[index] not in ("PASSED", "SKIPPED")
        )
        check(
            name,
            bool(cases) and not failed,
            f"{len(cases)} cases name it; on files {on_file.count('PASSED')} pass, on SQLite "
            f"{on_sqlite.count('PASSED')} pass and {on_sqlite.count('SKIPPED')} are file-only"
            + (f"; not passing: {failed}" if failed else ""),
        )


# --- C28: several writers of one text ------------------------------------------------


def two_writers(root: pathlib.Path, env: dict) -> tuple:
    """One writer puts a line at the head every half second; the other
    reads, thinks for half a second and adds a line at the end of what it
    read. Then two edits of one sentence written against one version."""
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        item_id = applied(
            client.call("text_write", {"path": "notes/shared.md", "body": "# Log\n\nmiddle\n"})
        )["item_id"]
        outcomes: dict = {"head": [], "tail": []}
        behind: list = []

        def head_writer() -> None:
            mine = Mcp(daemon.address)
            for turn in range(WRITES_EACH):
                seen = mine.call("text_read", {"item_id": item_id})["item"]
                done = edit(
                    mine, item_id, seen["version"], [{"before": 0, "new_text": f"head {turn}\n"}]
                )
                outcomes["head"].append(done["outcome"])
                if done["outcome"] == "applied":
                    behind.append(done["receipt"]["version"] - seen["version"] - 1)
                time.sleep(THINKING_SECONDS)

        def tail_writer() -> None:
            mine = Mcp(daemon.address)
            for turn in range(WRITES_EACH):
                seen = mine.call("text_read", {"item_id": item_id})["item"]
                time.sleep(THINKING_SECONDS)
                end = len(seen["body"].encode())
                done = edit(
                    mine, item_id, seen["version"], [{"before": end, "new_text": f"tail {turn}\n"}]
                )
                outcomes["tail"].append(done["outcome"])
                if done["outcome"] == "applied":
                    behind.append(done["receipt"]["version"] - seen["version"] - 1)

        writers = [threading.Thread(target=head_writer), threading.Thread(target=tail_writer)]
        for writer in writers:
            writer.start()
        for writer in writers:
            writer.join(timeout=120)
        final = client.call("text_read", {"item_id": item_id})["item"]
        lines = final["body"].splitlines()
        heads = [line for line in lines if line.startswith("head")]
        tails = [line for line in lines if line.startswith("tail")]
        every_edit_landed = outcomes == {
            "head": ["applied"] * WRITES_EACH,
            "tail": ["applied"] * WRITES_EACH,
        }
        both_are_there = (
            heads == [f"head {turn}" for turn in reversed(range(WRITES_EACH))]
            and tails == [f"tail {turn}" for turn in range(WRITES_EACH)]
            and "middle" in lines
            and final["version"] == 1 + 2 * WRITES_EACH
        )

        plan = "# Plan\n\nStatus: pending.\n\nNotes: none yet.\n"
        other = applied(client.call("text_write", {"path": "notes/plan.md", "body": plan}))
        first = [{"old_text": "Status: pending.", "new_text": "Status: approved."}]
        applied(edit(client, other["item_id"], 1, first))
        later = [
            {"old_text": "none yet", "new_text": "one"},
            {"old_text": "Status: pending.", "new_text": "Status: rejected."},
        ]
        refused = edit(client, other["item_id"], 1, later)
        violation = (refused.get("violations") or [{}])[0]
        after = client.call("text_read", {"item_id": other["item_id"]})["item"]
        conflict_is_told = (
            refused["outcome"] == "rejected"
            and violation.get("code") == "edit_conflict"
            and violation.get("details") == {"edit": "1", "by_version": "2"}
            and (after["version"], "none yet" in after["body"]) == (2, True)
        )
    finally:
        daemon.stop()
    holds = every_edit_landed and both_are_there and any(behind) and conflict_is_told
    return holds, (
        f"{sum(len(done) for done in outcomes.values())} edits by two writers, "
        f"{sum(done.count('applied') for done in outcomes.values())} applied at the first call, "
        f"{sum(1 for versions in behind if versions)} of them written against a version that "
        f"was no longer the current one; both writers' lines are there in order: "
        f"{both_are_there}; the later edit of one sentence is refused with "
        f"{violation.get('code')} {violation.get('details')} and nothing of it is applied: "
        f"{conflict_is_told}"
    )


# --- C29: keyframes and patches ------------------------------------------------------


def records_of(root: pathlib.Path, composition: str) -> list:
    """Every record of the tenant's log: its format, how many bytes it takes
    where the composition keeps it, and the record as `engramd records` opens
    it. What a record holds is sealed in the log, so the record is read
    through the command that opens it; the format and the size are read
    where the log keeps them."""
    if composition == "file":
        kept = []
        for line in (root / "tenant-a" / "log.jsonl").read_text(encoding="utf-8").splitlines():
            header, _ = split_log_line(line)
            kept.append((header["position"], header["format"], len(line.encode()) + 1))
    else:
        database = sqlite3.connect(f"file:{root / 'engram.db'}?mode=rw", uri=True, timeout=5)
        try:
            rows = database.execute(
                "SELECT position, format, bytes, checksum, operation FROM log "
                "WHERE tenant = ? ORDER BY position",
                ("tenant-a",),
            ).fetchall()
        finally:
            database.close()
        kept = [
            (position, written, len(record) + len(checksum) + len(operation or ""))
            for position, written, record, checksum, operation in rows
        ]
    opened = {
        entry["position"]: entry["record"]
        for entry in opened_records(root, "tenant-a", without_index(root, composition))
    }
    return [(written, size, opened[position]) for position, written, size in kept]


def keyframes_and_patches(root: pathlib.Path, composition: str) -> tuple:
    daemon = Daemon(root, extra_env=without_index(root, composition))
    try:
        client = Mcp(daemon.address)
        client.timeout = 60.0
        bodies = [(LINE * (BIG_BYTES // len(LINE) + 1))[:BIG_BYTES]]
        item_id = applied(client.call("text_write", {"path": "docs/big.md", "body": bodies[0]}))[
            "item_id"
        ]
        for change in range(SMALL_CHANGES):
            addition = f"change {change:>4}: {'.' * 26}\n"
            applied(client.call("text_append", {"path": "docs/big.md", "addition": addition}))
            bodies.append(bodies[-1] + addition)
        differing = [
            version
            for version, body in enumerate(bodies, start=1)
            if client.call("text_read", {"item_id": item_id, "version": version})["item"]["body"]
            != body
        ]
        declared = client.call("describe", {})["limits"]["version_records"]
    finally:
        daemon.stop()
    records = records_of(root, composition)
    formats = sorted({kept for kept, _, _ in records})
    growth = records[1][1]
    # How far each version stands from the whole copy before it: the patches
    # walked back to a record that holds the text whole, that record counted.
    whole_at: dict = {}
    furthest = 0
    for position, (_, _, record) in enumerate(records, start=1):
        value = record["effects"][0]["value"]
        if value["kind"] == "text":
            whole_at[position] = 1
        else:
            whole_at[position] = whole_at[value["base"]] + 1
        furthest = max(furthest, whole_at[position])
    whole = sum(1 for steps in whole_at.values() if steps == 1)
    holds = (
        len(bodies[0].encode()) == BIG_BYTES
        and growth <= KIB
        and not differing
        and furthest <= declared
        and formats
        and all(written >= 3 for written in formats)
        and 1 < whole < len(records) // 8
    )
    return holds, (
        f"on {composition}: a 40-byte change to a {BIG_BYTES}-byte text adds a record of "
        f"{growth} bytes; after {SMALL_CHANGES} changes {len(bodies) - len(differing)} of "
        f"{len(bodies)} versions read back as they were; {whole} of {len(records)} records "
        f"hold the text whole and no version stands more than {furthest} records from one "
        f"(declared: {declared}); formats written: {formats}"
    )


# --- C33: the position arithmetic ----------------------------------------------------


def kernel_edit_tests() -> subprocess.CompletedProcess:
    return ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-kernel",
            "--test",
            "edit",
            "--test",
            "text_edit",
        ]
    )


def nothing_lost() -> tuple:
    """The property tests of the kernel and the data plane, then the eight
    breaks: each is put into the kernel, must turn a test red, and is taken
    out again."""
    source = REPO / KERNEL_EDIT
    clean = ran(["git", "diff", "--quiet", "--", KERNEL_EDIT]).returncode == 0
    if not clean:
        return False, f"{KERNEL_EDIT} has uncommitted changes; the breaks are not tried over them"
    whole = ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-kernel",
            "-p",
            "engram-data",
        ],
        seconds=3600,
    )
    results = re.findall(r"^test result: (\w+)\. (\d+) passed; (\d+) failed", whole.stdout, re.M)
    passed = sum(int(count) for _, count, _ in results)
    properties = whole.returncode == 0 and all(result == "ok" for result, _, _ in results)
    original = source.read_text(encoding="utf-8")
    caught = []
    escaped = []
    try:
        for what, old, new in BREAKS:
            if original.count(old) != 1:
                escaped.append(f"{what} (the text to break is there {original.count(old)} times)")
                continue
            source.write_text(original.replace(old, new), encoding="utf-8")
            red = kernel_edit_tests()
            failed = re.findall(r"^test (\S+) \.\.\. FAILED", red.stdout, re.M)
            if red.returncode != 0 and failed:
                caught.append(what)
            else:
                escaped.append(what)
    finally:
        source.write_text(original, encoding="utf-8")
    restored = kernel_edit_tests().returncode == 0
    holds = properties and len(caught) == len(BREAKS) and not escaped and restored
    return holds, (
        f"cargo test of the kernel and the data plane exits {whole.returncode} with {passed} "
        f"tests passed; {len(caught)} of {len(BREAKS)} breaks of the position arithmetic turn a "
        f"kernel test red"
        + (f", not noticed: {escaped}" if escaped else "")
        + f"; the source is as it was and green again: {restored}"
    )


# --- C34: real agents ------------------------------------------------------------------


def real_agents(out: pathlib.Path | None) -> tuple:
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "coedit"]
    if out is not None:
        command += ["--out", str(out)]
    run = ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("coedit")]
    return run.returncode == 0, " | ".join(line[:170] for line in lines) or run.stdout[-300:]


# --- C35: the face, and nothing else moved -------------------------------------------


# The eleventh run taught the seventh run's script to compare the sixth
# run's script across the changes of later runs; what it added is taken
# out before comparing that script with the text the run ended with.
SIXTH_CHANGED_BLOCK = re.compile(
    r"^# The eleventh run split the content role.*?(?=^def sixth_script_as_it_was)",
    re.MULTILINE | re.DOTALL,
)
SIXTH_CHANGED_LOOP = re.compile(
    r"^        for stands, was in SIXTH_CHANGED:\n"
    r"^            text = text\.replace\(stands, was\)\n",
    re.MULTILINE,
)


def seventh_script_as_it_was() -> bool:
    """Whether the seventh run's script is the one that run ended with, but
    for the tool count and its C23 section."""

    def comparable(text: str) -> str:
        text = SIXTH_CHANGED_LOOP.sub("", SIXTH_CHANGED_BLOCK.sub("", text))
        outside = text[: text.index(C23_STARTS)] + text[text.index(C23_ENDS) :]
        return TOOL_COUNT.sub("", outside)

    then = ran(["git", "show", f"{SEVENTH_HEAD}:scripts/acceptance_seventh_slice.py"])
    now = (REPO / "scripts" / "acceptance_seventh_slice.py").read_text(encoding="utf-8")
    return then.returncode == 0 and comparable(then.stdout) == comparable(now)


def face_and_earlier_runs(root: pathlib.Path, host: pathlib.Path | None, with_agent: bool) -> tuple:
    face, face_said = seventh.face_and_contract(root)
    edits = ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-data",
            "--test",
            "differential_edits",
        ],
        seconds=3600,
    )
    same_on_each = edits.returncode == 0 and "2 passed" in edits.stdout
    untouched = seventh_script_as_it_was()
    command = [sys.executable, "scripts/acceptance_seventh_slice.py"]
    if host is not None:
        command += ["--with-host", str(host)]
    if with_agent:
        command += ["--with-agent"]
    earlier = ran(command, seconds=5 * 3600)
    said = " ".join(
        name if verdict == "PASS" else f"{name}:{verdict}"
        for name, verdict in re.findall(r"^(C\d+) +(PASS|FAIL|NOT RUN)\b", earlier.stdout, re.M)
    )
    expected = SEVENTH_PASSES.format(c25="C25" if with_agent else "C25:NOT RUN")
    earlier_hold = said == expected and earlier.returncode == (0 if with_agent else 3)
    holds = face and same_on_each and untouched and earlier_hold
    return holds, (
        f"{face_said}; a history of edits answers every read the same on memory, files and "
        f"SQLite: {same_on_each}; the seventh run's script, as that run left it but for the "
        f"tool count and its C23 section ({untouched}), exits {earlier.returncode} with: {said}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Eighth-run acceptance.")
    parser.add_argument("--with-host", type=pathlib.Path, help="a built omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run C34 with real sessions")
    parser.add_argument("--agent-out", type=pathlib.Path, help="where C34 keeps its transcripts")
    parser.add_argument("--only", help="comma-separated criteria to run, for example C28,C29")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        by_the_cases(wanted)
        for composition in COMPOSITIONS:
            if wanted("C28"):
                data = root / f"c28-{composition}"
                data.mkdir()
                env = without_index(data, composition)
                criterion("C28", lambda data=data, env=env: two_writers(data, env))
        for composition in COMPOSITIONS:
            if wanted("C29"):
                data = root / f"c29-{composition}"
                data.mkdir()
                criterion(
                    "C29",
                    lambda data=data, composition=composition: keyframes_and_patches(
                        data, composition
                    ),
                )
        if wanted("C33"):
            criterion("C33", nothing_lost)
        if wanted("C34"):
            if arguments.with_agent:
                criterion("C34", lambda: real_agents(arguments.agent_out))
            else:
                not_run("C34", "real agent sessions run only with --with-agent")
        if wanted("C35"):
            criterion("C35", lambda: face_and_earlier_runs(root, host, arguments.with_agent))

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
    print("all eighth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
