#!/usr/bin/env python3
"""End-to-end acceptance for the tenth run: domains, constraints and policy.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

    C13  two domains keep their own paths, types, grants and searches
    C14  a second-layer guard judges every write once activated
    C15  a third-layer shape judges every new edge, a warning bound lets it in
    C16  150 violations of two rules come back in two buckets
    C17  a changeset is the definition only once activated, through every
         cell of its table and across a crash
    C18  making a field required waits until what stands has it
    C19  the evolution classes agree with the SMT classifier's answers
    C20  each policy promise is kept or refused by name, the most specific
         rule holds, and an immutable prefix takes appends only
    C21  changing a definition needs define; system types stay out of sight
    C22  a write of 100 nodes and 99 edges under a guard and an acyclic
         shape costs no more than 1.5 times the baseline, on both
         compositions
    C23  a real agent records notes under a domain's rules, keeps them, and
         names what broke them
    C24  28 tools, each named by the session instructions, the plugin's
         copies equal; describe lists domains and model; the governance
         history answers the same on four compositions; the ninth run's
         script, with a host and real agents, reaches the verdicts that run
         ended with and is as it was but for the tool count
    C25  only engram-access decides, and the data plane stands without the
         boundary
    C26  the whole-run readings and mutation dispositions are on file

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.

Usage:
    python3 scripts/acceptance_tenth_slice.py
    python3 scripts/acceptance_tenth_slice.py --with-host <omne-harness-lite checkout> --with-agent
    python3 scripts/acceptance_tenth_slice.py --only C22
"""

from __future__ import annotations

import argparse
import ast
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
    for name in (
        "test_domain_line.py",
        "test_guard_line.py",
        "test_shape_line.py",
        "test_model_line.py",
        "test_tighten_line.py",
        "test_policy_line.py",
    )
]
BY_CASES = ("C13", "C14", "C15", "C16", "C17", "C18", "C20", "C21")
# The commit the ninth run's script is compared with: where that run ended.
# It may differ from it only in how many tools it expects.
NINTH_HEAD = "dd6183e"
TOOL_COUNT_LINE = re.compile(r"held = len\(TOOLS\) == \d+ and")
# The eleventh run gave the ninth run's script more to take out of the
# eighth run's script before comparing it with its own; those lines are
# taken out here too.
LATER_BLOCK = re.compile(
    r"^# The eleventh run made the eighth run's script.*?"
    r"^# --- the eleventh run's additions end ---\n",
    re.MULTILINE | re.DOTALL,
)
LATER_LINE = re.compile(
    r"^        text = JSON_IMPORT\.sub\(\"\", RECORDS_OF\.sub\(\"\", "
    r"OPENED_IMPORT\.sub\(\"\", text\)\)\)\n"
    r"^        text = SEVENTH_LATER_BLOCK\.sub\(\"\", SEVENTH_LATER_LINE\.sub\(\"\", text\)\)\n",
    re.MULTILINE,
)
# What that script prints when every criterion holds: C11 prints once per
# composition.
NINTH_PASSES = "C2 C3 C5 C6 C7 C8 C9 C10 C4 C11 C11 C12 C1"
INSTRUCTIONS = REPO / "contracts" / "engram" / "v1" / "instructions.md"
NEW_PATHS = ["domains", "model"]
EVIDENCE = REPO / "tmp" / "govern-line" / "evidence"

# --- C22: what constraints cost a write ---------------------------------------------

RUNS = 10
SLOWER = 1.5
# The median of one graph_write of 100 nodes and 99 edges, in milliseconds,
# at the start commit (spec C22).
BASELINE = {"file": 65.6, "sqlite": 102.4}
TASK = {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}
DEPENDS_ON = {"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"]}
RULES = [
    {"kind": "guard", "name": "titled", "on_type": "task", "program": "has(self.title)"},
    {"kind": "shape", "name": "no_loops", "edge_type": "depends_on", "acyclic": True},
]


def batch(base: int) -> dict:
    """100 new nodes and the 99 edges of a chain through them."""
    nodes = [
        {
            "type": "task",
            "key": f"w{n}",
            "fields": [{"name": "title", "type": "text", "value": f"w {n}"}],
        }
        for n in range(base, base + 100)
    ]
    edges = [
        {
            "type": "depends_on",
            "from": {"type": "task", "key": f"w{n}"},
            "to": {"type": "task", "key": f"w{n + 1}"},
        }
        for n in range(base, base + 99)
    ]
    return {"nodes": nodes, "edges": edges}


def write_cost(root: pathlib.Path, composition: str) -> tuple[bool, str]:
    data = root / f"c22-{composition}"
    data.mkdir()
    daemon = Daemon(data, extra_env=composition_env(data, composition))
    try:
        owner = Mcp(daemon.address, "token-a")
        owner.timeout = 60.0
        proposed = owner.call("model_change", {"types": [TASK, DEPENDS_ON], "constraints": RULES})
        activated = owner.call(
            "model_change", {"action": "activate", "changeset": proposed["changeset"]}
        )
        assert activated["outcome"] == "activated", activated
        # The chain the baseline wrote into: 500 nodes, in five batches.
        for start in range(0, 500, 100):
            assert owner.call("graph_write", batch(start))["outcome"] == "applied"
        samples = []
        for run in range(RUNS):
            started = time.perf_counter()
            written = owner.call("graph_write", batch(10_000 + run * 1000))
            samples.append((time.perf_counter() - started) * 1e3)
            assert written["outcome"] == "applied", written
        took = statistics.median(samples)
        bound = BASELINE[composition] * SLOWER
        return took <= bound, (
            f"on {composition}: median {took:.1f} ms of {RUNS} writes under a guard and an "
            f"acyclic shape, bound {bound:.1f} ms; slowest {max(samples):.1f}"
        )
    finally:
        daemon.stop()


# --- the criteria the end-to-end cases decide -----------------------------------------


def cases_by_criterion() -> dict:
    """Each case of the six files under each criterion its docstring names
    at its start, as in `C17 through the tools`."""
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
        seconds=3600,
    )
    outcomes: dict = {}
    for outcome, name in seventh.OUTCOME.findall(run.stdout):
        if outcomes.get(name, "PASSED") == "PASSED":
            outcomes[name] = outcome
    return outcomes


def rust_suites() -> dict:
    """The Rust tests some criteria rest on, each with how it came out."""
    suites = {
        "C14": ["-p", "engram-kernel", "--test", "guard"],
        "C15": [
            "-p",
            "engram-kernel",
            "--test",
            "shape",
            "-p",
            "engram-data",
            "--test",
            "constraints",
        ],
        "C16": ["-p", "engram-kernel", "--test", "aggregate"],
        "C17": ["-p", "engram-data", "--test", "changeset"],
        "C20": ["-p", "engram-kernel", "--test", "policy"],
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
        held = bool(cases) and not failed and suite_held
        check(
            name,
            held,
            f"{len(cases)} cases name it; on files {on_file.count('PASSED')} pass, on SQLite "
            f"{on_sqlite.count('PASSED')} pass"
            + (f"; not passing: {failed}" if failed else "")
            + (f"; {suite_said}" if suite_said else ""),
        )


# --- C19: the evolution classes ---------------------------------------------------------


def evolution() -> tuple[bool, str]:
    run = ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-kernel",
            "--test",
            "evolve",
        ],
        seconds=1800,
    )
    passed = sum(int(count) for count in re.findall(r"(\d+) passed", run.stdout))
    answers = (
        REPO / "rust" / "crates" / "engram-kernel" / "tests" / "fixtures" / "evolve-answers.json"
    )
    return run.returncode == 0 and passed > 0 and answers.exists(), (
        f"cargo test -p engram-kernel --test evolve: exit {run.returncode}, {passed} passed; "
        f"the SMT answers file {'is' if answers.exists() else 'is not'} in the tree"
    )


# --- C24: the face and the runs before ---------------------------------------------------


def face(root: pathlib.Path) -> tuple[bool, str]:
    """The tool list, the session instructions, the plugin's copies of them,
    the access paths describe gives, and the governance history."""
    instructions = INSTRUCTIONS.read_text(encoding="utf-8")
    unnamed = [tool for tool in TOOLS if not re.search(rf"\b{re.escape(tool)}\b", instructions)]
    plugin = ran([sys.executable, "scripts/check_plugin.py"])
    size = len(instructions.encode())
    data = root / "c24"
    data.mkdir()
    daemon = Daemon(data)
    try:
        client = Mcp(daemon.address, "token-a")
        listed = [tool["name"] for tool in client.tools()]
        paths = [path["name"] for path in client.call("describe", {})["access_paths"]]
    finally:
        daemon.stop()
    history = ran(
        [
            "cargo",
            "test",
            "--manifest-path",
            "rust/Cargo.toml",
            "-p",
            "engram-data",
            "--test",
            "differential_governance",
        ],
        seconds=3600,
    )
    history_held = "a_history_of_governance_answers_the_same_on_every_composition ... ok" in (
        history.stdout
    )
    held = (
        len(TOOLS) == 28
        and sorted(listed) == sorted(TOOLS)
        and not unnamed
        and size <= 2048
        and plugin.returncode == 0
        and paths[-2:] == NEW_PATHS
        and history.returncode == 0
        and history_held
    )
    return held, (
        f"{len(listed)} tools listed, {len(TOOLS)} expected; instructions {size} bytes leave "
        f"unnamed: {unnamed or 'none'}; plugin check exit {plugin.returncode}; access paths end "
        f"{paths[-3:]}; the governance history on four compositions "
        f"{'holds' if history_held else 'does not hold'} (exit {history.returncode})"
    )


def ninth_script_as_it_was() -> bool:
    def comparable(text: str) -> str:
        text = LATER_BLOCK.sub("", LATER_LINE.sub("", text))
        return TOOL_COUNT_LINE.sub("", text)

    then = ran(["git", "show", f"{NINTH_HEAD}:scripts/acceptance_ninth_slice.py"])
    now = (REPO / "scripts" / "acceptance_ninth_slice.py").read_text(encoding="utf-8")
    return then.returncode == 0 and comparable(then.stdout) == comparable(now)


def earlier_runs(host: pathlib.Path | None, with_agent: bool) -> tuple[bool, str]:
    untouched = ninth_script_as_it_was()
    command = [sys.executable, "scripts/acceptance_ninth_slice.py"]
    if host is not None:
        command += ["--with-host", str(host)]
    if with_agent:
        command += ["--with-agent"]
    earlier = ran(command, seconds=6 * 3600)
    said = " ".join(
        name if verdict == "PASS" else f"{name}:{verdict}"
        for name, verdict in re.findall(r"^(C\d+)\s+(PASS|FAIL|NOT RUN)", earlier.stdout, re.M)
    )
    held = untouched and earlier.returncode == 0 and said == NINTH_PASSES
    # A wrapper that keeps only the verdict words loses why a nested
    # criterion failed; carry the lines that did not pass.
    failing = [
        line[:400]
        for line in earlier.stdout.splitlines()
        if re.match(r"^C\d+\s+(FAIL|NOT RUN)", line)
    ]
    return held, (
        f"the ninth run's script, as that run left it but for the tool count ({untouched}), "
        f"exits {earlier.returncode} with: {said}" + "".join(f" | {line}" for line in failing)
    )


# --- C23: a real agent ---------------------------------------------------------------------


def real_agent(out: pathlib.Path | None) -> tuple[bool, str]:
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "constrained"]
    if out is not None:
        command += ["--out", str(out)]
    run = ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("constrained")]
    return run.returncode == 0, " | ".join(line[:200] for line in lines) or run.stdout[-300:]


# --- C25 and C26 -----------------------------------------------------------------------------


def static_checks() -> tuple[bool, str]:
    access = ran([sys.executable, "scripts/check_access.py"])
    controls = ran([sys.executable, "scripts/check_negative_controls.py"], seconds=1800)
    said = " ".join(
        line.split()[1] for line in access.stdout.splitlines() if line[:4] in ("PASS", "FAIL")
    )
    return access.returncode == 0 and controls.returncode == 0, (
        f"check_access exit {access.returncode} ({said}); negative controls exit "
        f"{controls.returncode}: {controls.stdout.strip().splitlines()[-1:]}"
    )


def readings() -> tuple[bool, str]:
    files = [EVIDENCE / "leg9-mutants.md", EVIDENCE / "leg10-mutants.md"]
    missing = [path.name for path in files if not path.exists()]
    open_rows = [
        path.name
        for path in files
        if path.exists()
        and re.search(r"\|\s*(?:待处置|open)\s*\|", path.read_text(encoding="utf-8"))
    ]
    return not missing and not open_rows, (
        f"missing: {missing or 'none'}; survivors not yet disposed of in: {open_rows or 'none'}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Acceptance of the tenth run.")
    parser.add_argument("--with-host", type=pathlib.Path, help="an omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run the real agent criteria")
    parser.add_argument("--agent-out", type=pathlib.Path, help="where C23 keeps its transcripts")
    parser.add_argument("--only", help="comma-separated criteria to run, for example C22,C25")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        by_the_cases(wanted)
        if wanted("C19"):
            criterion("C19", evolution)
        for composition in COMPOSITIONS:
            if wanted("C22"):
                criterion("C22", lambda composition=composition: write_cost(root, composition))
        if wanted("C25"):
            criterion("C25", static_checks)
        if wanted("C26"):
            criterion("C26", readings)
        if wanted("C23"):
            if arguments.with_agent:
                criterion("C23", lambda: real_agent(arguments.agent_out))
            else:
                not_run("C23", "real agent sessions run only with --with-agent")
        if wanted("C24"):

            def whole() -> tuple[bool, str]:
                face_held, face_said = face(root)
                earlier_held, earlier_said = earlier_runs(host, arguments.with_agent)
                return face_held and earlier_held, f"{face_said}; {earlier_said}"

            criterion("C24", whole)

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
    print("all tenth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
