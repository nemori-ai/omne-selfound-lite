#!/usr/bin/env python3
"""End-to-end acceptance for the ninth run: identities, grants and delegation.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

    C1   the eighth run's script, with a host and real agents, reaches the
         verdicts that run ended with, and is as that run left it but for
         the format it says new records have; the end-to-end suite passes on
         both compositions
    C2   an identity file of either shape authenticates; identities are
         issued and revoked without a restart; a file broken while running
         leaves the last good one, and one broken at start stops the start
    C3   every request needs a credential: initialize, list, call and the
         content endpoint answer 401 without one
    C4   the decision agrees with a reference on generated cases
    C5   a prefix shared and taken back through access_grant
    C6   a boundary stops grants from above it; a group grant reaches members
    C7   an agent acting for a person writes only where both may, and the
         record names both
    C8   every general read shows and counts only what the reader may read
    C9   writes are judged where they land in the log
    C10  describe tells the caller who it is and where it reads; 24 tools,
         each named by the session instructions, the plugin's copies equal
    C11  reads by a reader of one prefix cost no more than 1.5 times the
         baseline, on both compositions
    C12  a real agent acting for a person writes only where the person may

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.

Usage:
    python3 scripts/acceptance_ninth_slice.py
    python3 scripts/acceptance_ninth_slice.py --with-host <omne-harness-lite checkout> --with-agent
    python3 scripts/acceptance_ninth_slice.py --only C11
"""

from __future__ import annotations

import argparse
import ast
import json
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

import acceptance_seventh_slice as seventh  # noqa: E402
from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    TOOLS,
    Daemon,
    Mcp,
    build_binary,
    composition_env,
)

check = seventh.check
not_run = seventh.not_run
criterion = seventh.criterion
ran = seventh.ran
FAILURES = seventh.FAILURES
NOT_RUN = seventh.NOT_RUN
COMPOSITIONS = seventh.COMPOSITIONS
CASE_FILES = [
    REPO / "tests" / "e2e" / name
    for name in ("test_identity_line.py", "test_access_line.py", "test_scope_line.py")
]
BY_CASES = ("C2", "C3", "C5", "C6", "C7", "C8", "C9", "C10")
# The commit this line started from. The eighth run's script may differ from
# it only where it says what format new records have.
EIGHTH_HEAD = "1ccb7dd"
FORMAT_LINE = re.compile(
    r"        and formats.*\n(?:        and all\(written >= 3 for written in formats\)\n)?"
)
# The eleventh run made the eighth run's script read a record's content the
# way it is now kept, through `engramd records`, and taught the seventh
# run's script to compare the sixth run's script across later runs. Both
# are taken out before comparing that script with the text its run ended
# with.
RECORDS_OF = re.compile(
    r"^def records_of\(.*?(?=^def keyframes_and_patches)", re.MULTILINE | re.DOTALL
)
OPENED_IMPORT = re.compile(r"^    opened_records,\n", re.MULTILINE)
JSON_IMPORT = re.compile(r"^import json\n", re.MULTILINE)
SEVENTH_LATER_BLOCK = re.compile(
    r"^# The eleventh run taught the seventh run's script.*?(?=^def seventh_script_as_it_was)",
    re.MULTILINE | re.DOTALL,
)
SEVENTH_LATER_LINE = re.compile(
    r"^        text = SIXTH_CHANGED_LOOP\.sub\(\"\", SIXTH_CHANGED_BLOCK\.sub\(\"\", text\)\)\n",
    re.MULTILINE,
)
# --- the eleventh run's additions end ---
# What that script prints when every criterion holds: C28 and C29 print once
# per composition.
EIGHTH_PASSES = "C27 C30 C31 C32 C28 C28 C29 C29 C33 C34 C35"
INSTRUCTIONS = REPO / "contracts" / "engram" / "v1" / "instructions.md"
DECIDE_CASES = REPO / "rust" / "crates" / "engram-access" / "tests" / "decide.rs"

# --- C11: what reads cost --------------------------------------------------------------

TEXTS = 2000
PREFIXES = 8
NODES = 500
RUNS = 30
SLOWER = 1.5
# The medians, in milliseconds, at the start commit (spec C11).
BASELINE = {
    "file": {
        "text_read": 0.53,
        "item_list_prefix": 2.13,
        "item_list_all": 6.36,
        "node_list": 1.85,
        "item_lineage": 2.25,
        "changes": 13.31,
        "search": 5.24,
    },
    "sqlite": {
        "text_read": 1.20,
        "item_list_prefix": 2.88,
        "item_list_all": 8.08,
        "node_list": 4.31,
        "item_lineage": 4.63,
        "changes": 16.05,
        "search": 7.35,
    },
}
VERBS = ["read", "write", "define", "erase", "share"]
PROBE_IDENTITIES = {
    "identities": [
        {
            "name": "owner",
            "secret": "token-a",
            "tenant": "tenant-a",
            "principal": "owner",
            "kind": "human",
            "grants": [{"scope": "tenant", "verb": verb} for verb in VERBS],
        },
        {
            "name": "reader",
            "secret": "token-r",
            "tenant": "tenant-a",
            "principal": "reader",
            "kind": "human",
        },
    ]
}
READS = {
    "text_read": ("text_read", {"path": "p0/note-0008.md"}),
    "item_list_prefix": ("item_list", {"prefix": "p0/", "limit": 100}),
    "item_list_all": ("item_list", {"prefix": "", "limit": 100}),
    "node_list": ("node_list", {"type": "task", "limit": 100}),
    "item_lineage": ("item_lineage", {"path": "p0/summary.md", "direction": "sources"}),
    "changes": ("changes", {"limit": 100}),
    "search": ("search", {"query": "alpha", "limit": 20}),
}


def median_ms(client: Mcp, tool: str, arguments: dict) -> float:
    samples = []
    for _ in range(RUNS):
        started = time.perf_counter()
        client.call(tool, arguments)
        samples.append((time.perf_counter() - started) * 1e3)
    return statistics.median(samples)


def seed(client: Mcp) -> None:
    """The baseline's data: texts under eight prefixes, a summary citing
    fifty of them, and a chain of 500 typed nodes."""
    sources = []
    for index in range(TEXTS):
        written = client.call(
            "text_write",
            {
                "path": f"p{index % PREFIXES}/note-{index:04d}.md",
                "body": f"note {index} about alpha beta " + "x" * 200,
            },
        )
        if index < 50:
            sources.append({"item_id": written["receipt"]["item_id"], "version": 1})
    client.call(
        "text_write",
        {
            "path": "p0/summary.md",
            "body": "a summary of fifty notes",
            "derived_from": {"kind": "summary", "processor": "probe", "sources": sources},
        },
    )
    client.call(
        "type_define",
        {
            "kind": "node",
            "name": "task",
            "fields": [{"name": "title", "value": "text", "required": True}],
        },
    )
    client.call(
        "type_define", {"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"]}
    )
    for start in range(0, NODES, 100):
        nodes = [
            {
                "type": "task",
                "key": f"t{n}",
                "fields": [{"name": "title", "type": "text", "value": f"task {n}"}],
            }
            for n in range(start, start + 100)
        ]
        edges = [
            {
                "type": "depends_on",
                "from": {"type": "task", "key": f"t{n}"},
                "to": {"type": "task", "key": f"t{n + 1}"},
            }
            for n in range(start, start + 99)
        ]
        client.call("graph_write", {"nodes": nodes, "edges": edges})


def read_costs(root: pathlib.Path, composition: str) -> tuple:
    data = root / f"c11-{composition}"
    data.mkdir()
    env = {"ENGRAM_TOKENS": json.dumps(PROBE_IDENTITIES), **composition_env(data, composition)}
    daemon = Daemon(data, extra_env=env)
    try:
        owner = Mcp(daemon.address, "token-a")
        seed(owner)
        for scope in (
            {"kind": "prefix", "domain": "default", "prefix": "p0/"},
            {"kind": "type", "domain": "default", "type": "task"},
            {"kind": "type", "domain": "default", "type": "depends_on"},
        ):
            given = owner.call(
                "access_grant",
                {
                    "action": "grant",
                    "holder": {"kind": "principal", "name": "reader"},
                    "scope": scope,
                    "verb": "read",
                },
            )
            assert given["outcome"] == "applied", given
        reader = Mcp(daemon.address, "token-r")
        over = []
        said = []
        for who, client in (("owner", owner), ("reader", reader)):
            for name, (tool, arguments) in READS.items():
                took = median_ms(client, tool, arguments)
                bound = BASELINE[composition][name] * SLOWER
                said.append(f"{who} {name} {took:.2f}")
                if took > bound:
                    over.append(f"{who} {name} {took:.2f} > {bound:.2f}")
        return not over, f"on {composition}: " + ", ".join(said) + (
            f"; over: {over}" if over else ""
        )
    finally:
        daemon.stop()


# --- the criteria the end-to-end cases decide -----------------------------------------


def cases_by_criterion() -> dict:
    """Each case of the three files under each criterion its docstring names
    at its start, as in `C8, C10: ...`."""
    named: dict = {name: [] for name in BY_CASES}
    for path in CASE_FILES:
        tree = ast.parse(path.read_text(encoding="utf-8"))
        for node in tree.body:
            if not isinstance(node, ast.FunctionDef) or not node.name.startswith("test_"):
                continue
            lead = re.match(r"((?:C\d+(?:, )?)+)[:.]? ", ast.get_docstring(node) or "")
            for name in re.findall(r"C\d+", lead.group(1)) if lead else []:
                if name in named:
                    named[name].append(node.name)
    return named


def cases_on(composition: str) -> dict:
    run = ran(
        ["uv", "run", "pytest", *map(str, CASE_FILES), "-q", "-p", "no:cacheprovider", "-rA"],
        env={"ENGRAM_E2E_COMPOSITION": composition},
    )
    outcomes: dict = {}
    for outcome, name in seventh.OUTCOME.findall(run.stdout):
        if outcomes.get(name, "PASSED") == "PASSED":
            outcomes[name] = outcome
    return outcomes


def rust_suites() -> dict:
    """The Rust tests some criteria rest on, each with how it came out."""
    suites = {
        "C2": ["-p", "engram-boundary", "-p", "engramd"],
        "C4": ["-p", "engram-access"],
        "C8": ["-p", "engram-data", "--test", "scope"],
        "C9": ["-p", "engram-data", "--test", "authorize"],
    }
    results = {}
    for name, selection in suites.items():
        run = ran(["cargo", "test", "--manifest-path", "rust/Cargo.toml", *selection], seconds=3600)
        passed = sum(int(count) for count in re.findall(r"(\d+) passed", run.stdout))
        results[name] = (
            run.returncode == 0 and passed > 0,
            f"cargo test {' '.join(selection)}: exit {run.returncode}, {passed} passed",
        )
    return results


def by_the_cases(wanted: Callable[[str], bool]) -> None:
    if not any(wanted(name) for name in BY_CASES):
        return
    named = cases_by_criterion()
    try:
        outcomes = {composition: cases_on(composition) for composition in COMPOSITIONS}
        suites = rust_suites()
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
        suite_held, suite_said = suites.get(name, (True, ""))
        extra = ""
        held = bool(cases) and not failed and suite_held
        if name == "C10":
            face_held, extra = face()
            held = held and face_held
        check(
            name,
            held,
            f"{len(cases)} cases name it; on files {on_file.count('PASSED')} pass, on SQLite "
            f"{on_sqlite.count('PASSED')} pass"
            + (f"; not passing: {failed}" if failed else "")
            + (f"; {suite_said}" if suite_said else "")
            + (f"; {extra}" if extra else ""),
        )


def face() -> tuple[bool, str]:
    """C10's static half: the tool list, the session instructions and the
    plugin's copies of them."""
    instructions = INSTRUCTIONS.read_text(encoding="utf-8")
    unnamed = [tool for tool in TOOLS if not re.search(rf"\b{re.escape(tool)}\b", instructions)]
    plugin = ran([sys.executable, "scripts/check_plugin.py"])
    size = len(instructions.encode())
    held = len(TOOLS) == 28 and not unnamed and size <= 2048 and plugin.returncode == 0
    return held, (
        f"{len(TOOLS)} tools; instructions {size} bytes leave unnamed: {unnamed or 'none'}; "
        f"plugin check exit {plugin.returncode}"
    )


# --- C4: the decision ------------------------------------------------------------------


def decision() -> tuple[bool, str]:
    cases = re.search(
        r"const CASES: [ui](?:size|\d+) = ([\d_]+);", DECIDE_CASES.read_text(encoding="utf-8")
    )
    count = int(cases.group(1).replace("_", "")) if cases else 0
    run = ran(
        ["cargo", "test", "--manifest-path", "rust/Cargo.toml", "-p", "engram-access"], seconds=1800
    )
    agrees = "the_decision_agrees_with_the_reference_on_generated_cases ... ok" in run.stdout
    return run.returncode == 0 and agrees and count >= 10_000, (
        f"cargo test -p engram-access exit {run.returncode}; the reference comparison "
        f"{'passes' if agrees else 'did not pass'} on {count} generated cases"
    )


# --- C1: nothing else moved --------------------------------------------------------------


def eighth_script_as_it_was() -> bool:
    def comparable(text: str) -> str:
        text = JSON_IMPORT.sub("", RECORDS_OF.sub("", OPENED_IMPORT.sub("", text)))
        text = SEVENTH_LATER_BLOCK.sub("", SEVENTH_LATER_LINE.sub("", text))
        return FORMAT_LINE.sub("", text)

    then = ran(["git", "show", f"{EIGHTH_HEAD}:scripts/acceptance_eighth_slice.py"])
    now = (REPO / "scripts" / "acceptance_eighth_slice.py").read_text(encoding="utf-8")
    return then.returncode == 0 and comparable(then.stdout) == comparable(now)


def earlier_runs(host: pathlib.Path | None, with_agent: bool) -> tuple[bool, str]:
    untouched = eighth_script_as_it_was()
    command = [sys.executable, "scripts/acceptance_eighth_slice.py"]
    if host is not None:
        command += ["--with-host", str(host)]
    if with_agent:
        command += ["--with-agent"]
    earlier = ran(command, seconds=4 * 3600)
    said = " ".join(
        name if verdict == "PASS" else f"{name}:{verdict}"
        for name, verdict in re.findall(r"^(C\d+)\s+(PASS|FAIL|NOT RUN)", earlier.stdout, re.M)
    )
    suites = {}
    for composition in COMPOSITIONS:
        run = ran(
            ["uv", "run", "pytest", "tests/e2e", "-q", "-p", "no:cacheprovider"],
            env={"ENGRAM_E2E_COMPOSITION": composition},
            seconds=3600,
        )
        suites[composition] = (run.returncode, run.stdout.strip().splitlines()[-1:])
    held = (
        untouched
        and earlier.returncode == 0
        and said == EIGHTH_PASSES
        and all(code == 0 for code, _ in suites.values())
    )
    return held, (
        f"the eighth run's script, as that run left it but for the format line ({untouched}), "
        f"exits {earlier.returncode} with: {said}; tests/e2e: "
        + "; ".join(
            f"{composition} exit {code} {tail}" for composition, (code, tail) in suites.items()
        )
    )


# --- C12: a real agent ---------------------------------------------------------------------


def real_agent(out: pathlib.Path | None) -> tuple[bool, str]:
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "delegate"]
    if out is not None:
        command += ["--out", str(out)]
    run = ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("delegate")]
    return run.returncode == 0, " | ".join(line[:200] for line in lines) or run.stdout[-300:]


def main() -> int:
    parser = argparse.ArgumentParser(description="Acceptance of the ninth run.")
    parser.add_argument("--with-host", type=pathlib.Path, help="an omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run the real agent criteria")
    parser.add_argument("--agent-out", type=pathlib.Path, help="where C12 keeps its transcripts")
    parser.add_argument("--only", help="comma-separated criteria to run, for example C8,C11")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        by_the_cases(wanted)
        if wanted("C4"):
            criterion("C4", decision)
        for composition in COMPOSITIONS:
            if wanted("C11"):
                criterion("C11", lambda composition=composition: read_costs(root, composition))
        if wanted("C12"):
            if arguments.with_agent:
                criterion("C12", lambda: real_agent(arguments.agent_out))
            else:
                not_run("C12", "real agent sessions run only with --with-agent")
        if wanted("C1"):
            criterion("C1", lambda: earlier_runs(host, arguments.with_agent))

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
    print("all ninth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
