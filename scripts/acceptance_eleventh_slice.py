#!/usr/bin/env python3
"""End-to-end acceptance for the eleventh run: encryption, erasure, reclaim,
backup and restore.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

First acceptance run: encryption, keys and erasure
    C1   ten runs pass as they did, but for the listed exceptions
    C2   the supply-chain gate: advisories, licences, sources; tests locked
    C3   the key role: one conformance case per cell, on both backends
    C4   the master key: generated beside the data root, never in it
    C5   no plaintext in the authoritative copies
    C6   content encrypted per chunk; reading a range opens its chunks only
    C7   the erasure decision: one case per row of its table
    C8   erasure is total: every copy, every read shape, both compositions
    C9   erasure is closed under replay
    C10  policy answers by composition and tenant facts
    C11  rotation and the key-store backup
    C12  the face: 28 tools, the erasure tool, four error codes, lost grounding
    C13  a real agent erases a person's record as asked
    C14  the cost of a write: at most 1.5 times the start commit's

Second acceptance run: reclaim, baselines, backup and restore
    C15  the maintenance mark and the backup hold, both backends
    C16  reclaim: what stays, what goes, the ledger shrinks
    C17  reclaim under crashes; the order the protocol model ruled
    C18  old plaintext records retire once their prefix is reclaimed
    C19  backup while serving, restore into an empty root, verified
    C20  verify a serving tenant; export a tenant's content
    C21  bytes no one references are swept, leaving no dangling reference
    C22  a real agent works on, and speaks honestly about, a reclaimed item
    C23  the face across all runs; the first acceptance run rerun on the head
    C24  static checks: the cipher crates and the master key stay in one crate
    C25  the whole-run readings and mutation dispositions are on file

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.

Usage:
    python3 scripts/acceptance_eleventh_slice.py
    python3 scripts/acceptance_eleventh_slice.py --with-host <harness checkout> --with-agent
    python3 scripts/acceptance_eleventh_slice.py --only C14
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import statistics
import subprocess
import sys
import tempfile
import time

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))
sys.path.insert(0, str(REPO / "scripts"))

import acceptance_seventh_slice as seventh  # noqa: E402
import support  # noqa: E402  # pyright: ignore[reportMissingImports]
from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    OLD_DIRECTORIES,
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
EVIDENCE = REPO / "tmp" / "longrun-line" / "evidence"
# The start commit's program, kept for C14: the criterion is the ratio
# measured in the same run against this binary.
START_BINARY = EVIDENCE / "bin" / "engramd"
# The start commit of the line: the supply-chain check compares the
# workspace's direct dependencies against its own.
START_HEAD = "ee786765e98fac4c85930d1ae733a57e78dc2805"
# What the tenth run's script printed when every criterion held, in order.
TENTH_PASSES = "C13 C14 C15 C16 C17 C18 C20 C21 C19 C22 C22 C25 C26 C23 C24"
E2E = REPO / "tests" / "e2e"

# Every criterion of the two acceptance runs, in the spec's order.
CRITERIA = [
    "C1",
    "C2",
    "C3",
    "C4",
    "C5",
    "C6",
    "C7",
    "C8",
    "C9",
    "C10",
    "C11",
    "C12",
    "C13",
    "C14",
    "C15",
    "C16",
    "C17",
    "C18",
    "C19",
    "C20",
    "C21",
    "C22",
    "C23",
    "C24",
    "C25",
]


def spellings(needle: bytes) -> dict[str, bytes]:
    """The ways a copy may keep `needle`: as its bytes; as lowercase hex,
    which is how the file backend's checkpoint keeps keys and values; and
    reversed, which is how a finite-state term dictionary may lay out a run
    of single transitions."""
    return {"bytes": needle, "hex": needle.hex().encode(), "reversed": needle[::-1]}


def scan(roots: list[pathlib.Path], needles: list[bytes]) -> dict[bytes, list[str]]:
    """For each needle, where under `roots` it was found, as
    `<path> (<spelling>)`; a needle found nowhere maps to an empty list.

    The one way this run answers "can this string be found on disk": every
    regular file is read in full, as bytes, nothing decoded and nothing
    skipped. A copy that keeps its data compressed can hide a needle from
    any byte scan, so a check that wants "not found" first shows, in the
    same scenario, that the scan finds the needle in that copy.
    """
    hits: dict[bytes, list[str]] = {needle: [] for needle in needles}
    for root in roots:
        if root.is_file():
            candidates = [root]
        else:
            candidates = [
                pathlib.Path(directory) / name
                for directory, _, names in os.walk(root)
                for name in names
            ]
        for path in candidates:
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


# --- shared helpers -------------------------------------------------------------------


def cargo_test(selection: list[str], seconds: int = 3600) -> tuple[bool, str]:
    run = seventh.ran(
        ["cargo", "test", "--manifest-path", "rust/Cargo.toml", "--locked", *selection],
        seconds=seconds,
    )
    passed = sum(int(count) for count in re.findall(r"(\d+) passed", run.stdout))
    return run.returncode == 0 and passed > 0, (
        f"cargo test {' '.join(selection)}: exit {run.returncode}, {passed} passed"
    )


def outcomes_of(run: subprocess.CompletedProcess[str]) -> dict[str, str]:
    outcomes: dict[str, str] = {}
    for outcome, name in seventh.OUTCOME.findall(run.stdout):
        if outcomes.get(name, "PASSED") == "PASSED":
            outcomes[name] = outcome
    return outcomes


def e2e_files(names: list[str], composition: str, seconds: int = 3600):
    return seventh.ran(
        [
            "uv",
            "run",
            "pytest",
            *[str(E2E / name) for name in names],
            "-q",
            "-p",
            "no:cacheprovider",
            "-rA",
        ],
        env={"ENGRAM_E2E_COMPOSITION": composition},
        seconds=seconds,
    )


def lines_on_both(names: list[str]) -> tuple[bool, str]:
    """Every test of these files passes on both compositions; a case that
    is skipped is allowed (a case that only applies to one composition)."""
    held = True
    said = []
    for composition in COMPOSITIONS:
        run = e2e_files(names, composition)
        outcomes = outcomes_of(run)
        passed = sum(1 for value in outcomes.values() if value == "PASSED")
        failed = sorted(
            name for name, value in outcomes.items() if value not in ("PASSED", "SKIPPED")
        )
        held = held and run.returncode == 0 and not failed and passed > 0
        said.append(
            f"{composition}: {passed} pass"
            + (f", not passing: {failed[:6]}" if failed else "")
            + (f" (exit {run.returncode})" if run.returncode != 0 else "")
        )
    return held, "; ".join(said)


# --- C1: the tenth run as it was --------------------------------------------------------


def earlier_runs(host: pathlib.Path | None, with_agent: bool) -> tuple[bool, str]:
    """The tenth run's script, with a host and real agents, reaches the
    verdicts it ended with; the end-to-end suite passes on both
    compositions, old-format directories included."""
    command = [sys.executable, "scripts/acceptance_tenth_slice.py"]
    if host is not None:
        command += ["--with-host", str(host)]
    if with_agent:
        command += ["--with-agent"]
    tenth = seventh.ran(command, seconds=10 * 3600)
    said = " ".join(
        name if verdict == "PASS" else f"{name}:{verdict}"
        for name, verdict in re.findall(r"^(C\d+)\s+(PASS|FAIL|NOT RUN)", tenth.stdout, re.M)
    )
    tenth_held = tenth.returncode == 0 and said == TENTH_PASSES
    failing = [
        line[:300]
        for line in tenth.stdout.splitlines()
        if re.match(r"^C\d+\s+(FAIL|NOT RUN)", line)
    ]
    e2e_held, e2e_said = lines_on_both(sorted(path.name for path in E2E.glob("test_*.py")))
    return tenth_held and e2e_held, (
        f"the tenth run's script exits {tenth.returncode} with: {said}"
        + "".join(f" | {line}" for line in failing)
        + f"; e2e ({', '.join(OLD_DIRECTORIES)} fixtures included): {e2e_said}"
    )


# --- C2: the supply-chain gate ------------------------------------------------------------


def workspace_dependencies(text: str) -> set[str]:
    names: set[str] = set()
    inside = False
    for line in text.splitlines():
        if line.startswith("[workspace.dependencies]"):
            inside = True
            continue
        if inside and line.startswith("["):
            break
        if inside:
            found = re.match(r"^([A-Za-z0-9_-]+)\s*=", line)
            if found:
                names.add(found.group(1))
    return names


def supply_chain() -> tuple[bool, str]:
    t1 = seventh.ran([sys.executable, "scripts/check.py", "--tier", "t1"], seconds=1800)
    now = workspace_dependencies((REPO / "rust" / "Cargo.toml").read_text(encoding="utf-8"))
    then = seventh.ran(["git", "show", f"{START_HEAD}:rust/Cargo.toml"])
    before = workspace_dependencies(then.stdout) if then.returncode == 0 else set()
    added = sorted(now - before)
    deny = (REPO / "rust" / "deny.toml").is_file()
    held = t1.returncode == 0 and deny and added == ["aes-gcm", "aes-kw", "zeroize"]
    return held, (
        f"check.py --tier t1 exit {t1.returncode}; rust/deny.toml {'is' if deny else 'is not'} "
        f"in the tree; direct dependencies added since the start commit: {added}"
    )


# --- C3, C4: the key role and the master key ----------------------------------------------


def key_role(root: pathlib.Path) -> tuple[bool, str]:
    port_held, port_said = cargo_test(
        ["-p", "engram-store-fs", "-p", "engram-store-sqlite", "--test", "keys_port"]
    )
    data = root / "c3"
    data.mkdir()
    daemon = Daemon(data)
    try:
        client = Mcp(daemon.address, "token-a")
        composition = client.call("describe", {})["composition"]
    finally:
        daemon.stop()
    keeper = composition.get("keys", {}).get("name")
    return (
        port_held and keeper is not None,
        f"{port_said}; describe names the key role's keeper: {keeper}",
    )


def master_key() -> tuple[bool, str]:
    return lines_on_both(["test_keys_line.py"])


# --- C5, C6: no plaintext, and encrypted content -----------------------------------------


def no_plaintext() -> tuple[bool, str]:
    seal_held, seal_said = cargo_test(["-p", "engram-data", "--test", "seal"])
    e2e_held, e2e_said = lines_on_both(["test_seal_line.py", "test_media_line.py"])
    return seal_held and e2e_held, f"{seal_said}; {e2e_said}"


def encrypted_content() -> tuple[bool, str]:
    port_held, port_said = cargo_test(["-p", "engram-data", "--test", "content_port"])
    blob_held, blob_said = cargo_test(["-p", "engram-store-fs", "--test", "blob_port"])
    e2e_held, e2e_said = lines_on_both(["test_media_line.py", "test_upload_line.py"])
    big = EVIDENCE / "s04-real04.json"
    recorded = json.loads(big.read_text(encoding="utf-8")) if big.is_file() else {}
    measured = (
        recorded.get("ranges_equal") is True
        and isinstance(recorded.get("ratio"), (int, float))
        and recorded["ratio"] <= 3.0
        and recorded.get("big_parts") == 128
    )
    if recorded:
        big_said = f"ratio {recorded.get('ratio')}, {recorded.get('big_parts')} parts"
    else:
        big_said = "missing"
    return port_held and blob_held and e2e_held and measured, (
        f"{port_said}; {blob_said}; {e2e_said}; the 1 GiB run recorded: {big_said}"
    )


# --- C7 to C11: the erasure, its replay, policy, and rotation -----------------------------


def erasure_decision() -> tuple[bool, str]:
    return cargo_test(["-p", "engram-kernel", "--test", "erase"])


def erasure_total() -> tuple[bool, str]:
    e2e_held, e2e_said = lines_on_both(["test_erase_line.py"])
    index_held, index_said = cargo_test(
        ["-p", "engram-index-tantivy", "--test", "port", "an_erasure"]
    )
    merge = EVIDENCE / "s06-merge.json"
    recorded = json.loads(merge.read_text(encoding="utf-8")) if merge.is_file() else {}
    copies = recorded.get("copies", [])
    merge_ok = bool(copies) and all(copy.get("done") for copy in copies)
    return e2e_held and index_held and merge_ok, (
        f"{e2e_said}; {index_said}; the 300-text run recorded {len(copies)} copies, "
        f"all done: {merge_ok}"
    )


def erasure_replay() -> tuple[bool, str]:
    return cargo_test(["-p", "engram-data", "--test", "erase_replay"])


def policy_answers() -> tuple[bool, str]:
    return lines_on_both(["test_policy_line.py"])


def rotation() -> tuple[bool, str]:
    e2e_held, e2e_said = lines_on_both(["test_rotation_line.py"])
    keyring_held, keyring_said = cargo_test(["-p", "engram-data", "--test", "keyring"])
    real = EVIDENCE / "s07-real.json"
    recorded = json.loads(real.read_text(encoding="utf-8")) if real.is_file() else []
    sequence_ok = False
    if isinstance(recorded, list) and recorded:
        sequence_ok = True
        for one in recorded:
            keys = [
                step["keys"]["not_permanent_erasures"] for step in one["steps"] if "keys" in step
            ]
            sequence_ok = sequence_ok and keys[:4] == [0, 1, 1, 0]
    return e2e_held and keyring_held and sequence_ok, (
        f"{e2e_said}; {keyring_said}; the real run's counts after start, erase, rotate, "
        f"retire: {sequence_ok}"
    )


# --- C12: the face and what it says of itself --------------------------------------------


def face() -> tuple[bool, str]:
    instructions = (REPO / "contracts" / "engram" / "v1" / "instructions.md").read_text(
        encoding="utf-8"
    )
    unnamed = [tool for tool in TOOLS if not re.search(rf"\b{re.escape(tool)}\b", instructions)]
    size = len(instructions.encode())
    plugin = seventh.ran([sys.executable, "scripts/check_plugin.py"])
    common = json.loads(
        (REPO / "contracts" / "engram" / "v1" / "common.schema.json").read_text(encoding="utf-8")
    )
    codes = set(common["$defs"]["ErrorCode"]["enum"])
    new_codes = {"erased", "history_expired", "under_legal_hold", "erasure_not_declared"}
    lineage = json.loads(
        (REPO / "contracts" / "engram" / "v1" / "lineage.schema.json").read_text(encoding="utf-8")
    )
    lost = "lost_grounding" in json.dumps(lineage)
    describe = json.loads(
        (REPO / "contracts" / "engram" / "v1" / "describe.schema.json").read_text(encoding="utf-8")
    )
    served = describe["$defs"]["DescribeResult"]["oneOf"][0]
    carried = {"erasure", "keys"} <= set(served["required"])
    by_cases, said = lines_on_both(["test_erase_line.py"])
    held = (
        len(TOOLS) == 28
        and not unnamed
        and size <= 2048
        and plugin.returncode == 0
        and new_codes <= codes
        and lost
        and carried
        and by_cases
    )
    return held, (
        f"{len(TOOLS)} tools; instructions {size} bytes leave unnamed: {unnamed or 'none'}; "
        f"plugin check exit {plugin.returncode}; error codes present: {sorted(new_codes & codes)}; "
        f"lost_grounding in the lineage contract: {lost}; describe carries erasure and keys: "
        f"{carried}; erase cases: {said}"
    )


# --- C13: a real agent erases a person's record -------------------------------------------


def real_agent(out: pathlib.Path | None) -> tuple[bool, str]:
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "forget"]
    if out is not None:
        command += ["--out", str(out)]
    run = seventh.ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("forget")]
    judges = seventh.ran(
        ["uv", "run", "pytest", "tests/unit/test_agent_judge.py", "-q"], seconds=600
    )
    return run.returncode == 0 and judges.returncode == 0, (
        " | ".join(line[:220] for line in lines) or run.stdout[-300:]
    ) + f"; judge controls exit {judges.returncode}"


# --- C14: what a write costs --------------------------------------------------------------


WRITE_RUNS = 30
WRITE_ROUNDS = 3
WRITE_KINDS = ("text_write", "text_append", "text_edit")
SLOWER = 1.5
PROBE_BODY = "note about alpha beta gamma " + "x" * 240


def minutes_of(times: list[float]) -> float:
    return statistics.median(times)


def probe_writes(binary: pathlib.Path, composition: str) -> dict[str, float]:
    """Median milliseconds of a new text, an append and an edit, on a fresh
    data root with the given program."""
    support.BINARY = binary
    try:
        with tempfile.TemporaryDirectory() as scratch:
            data = pathlib.Path(scratch) / f"data-{composition}"
            data.mkdir()
            env = composition_env(data, composition)
            if binary == START_BINARY and "ENGRAM_COMPOSITION" in env:
                # The start commit's program has no key role and refuses one.
                written = pathlib.Path(env["ENGRAM_COMPOSITION"])
                declared = json.loads(written.read_text())
                declared["roles"].pop("keys", None)
                written.write_text(json.dumps(declared))
            daemon = Daemon(data, extra_env=env)
            try:
                client = Mcp(daemon.address, "token-a")
                client.timeout = 60.0
                new_text: list[float] = []
                for number in range(WRITE_RUNS):
                    began = time.perf_counter()
                    answer = client.call(
                        "text_write",
                        {"path": f"p0/new-{number:04d}.md", "body": PROBE_BODY + f" {number}"},
                    )
                    new_text.append((time.perf_counter() - began) * 1e3)
                    assert answer["outcome"] == "applied", answer
                written = client.call("text_write", {"path": "p0/append.md", "body": PROBE_BODY})
                assert written["outcome"] == "applied"
                appended: list[float] = []
                for _ in range(WRITE_RUNS):
                    began = time.perf_counter()
                    answer = client.call(
                        "text_append", {"path": "p0/append.md", "addition": " more"}
                    )
                    appended.append((time.perf_counter() - began) * 1e3)
                    assert answer["outcome"] == "applied", answer
                started = client.call("text_write", {"path": "p0/edit.md", "body": PROBE_BODY})
                assert started["outcome"] == "applied", started
                item_id = started["receipt"]["item_id"]
                version = started["receipt"]["version"]
                edited: list[float] = []
                for step in range(WRITE_RUNS):
                    began = time.perf_counter()
                    answer = client.call(
                        "text_edit",
                        {
                            "item_id": item_id,
                            "based_on": version,
                            "edits": [{"before": 0, "new_text": f"edit {step}\n"}],
                        },
                    )
                    edited.append((time.perf_counter() - began) * 1e3)
                    assert answer["outcome"] == "applied", answer
                    version = answer["receipt"]["version"]
                return {
                    "text_write": minutes_of(new_text),
                    "text_append": minutes_of(appended),
                    "text_edit": minutes_of(edited),
                }
            finally:
                daemon.stop()
    finally:
        support.BINARY = REPO / "rust" / "target" / "debug" / "engramd"


def write_cost() -> tuple[bool, str]:
    if not START_BINARY.is_file():
        raise FileNotFoundError(f"the start commit's program is missing: {START_BINARY}")
    now_binary = REPO / "rust" / "target" / "debug" / "engramd"
    build_binary()
    held = True
    said = []
    for composition in COMPOSITIONS:
        ratios: dict[str, list[float]] = {kind: [] for kind in WRITE_KINDS}
        for _ in range(WRITE_ROUNDS):
            before = probe_writes(START_BINARY, composition)
            after = probe_writes(now_binary, composition)
            for kind in WRITE_KINDS:
                ratios[kind].append(
                    after[kind] / before[kind] if before[kind] > 0 else float("inf")
                )
        for kind in WRITE_KINDS:
            # The ratio the criterion reads is the median of the rounds; every
            # round is printed beside it.
            ratio = statistics.median(ratios[kind])
            held = held and ratio <= SLOWER
            rounds = ", ".join(f"{value:.2f}x" for value in ratios[kind])
            said.append(f"{composition} {kind}: rounds {rounds}; median {ratio:.2f}x")
    return held, "; ".join(said)


# --- C15 to C22: maintenance, reclaim, retirement, backup, verify, export, sweep, expired --


def maintenance() -> tuple[bool, str]:
    ports_held, ports_said = cargo_test(
        ["-p", "engram-store-fs", "-p", "engram-store-sqlite"], seconds=3600
    )
    e2e_held, e2e_said = lines_on_both(["test_maintenance_line.py"])
    return ports_held and e2e_held, f"{ports_said}; {e2e_said}"


def reclaim() -> tuple[bool, str]:
    rust_held, rust_said = cargo_test(["-p", "engram-data", "--test", "reclaim"])
    e2e_held, e2e_said = lines_on_both(["test_reclaim_line.py"])
    return rust_held and e2e_held, f"{rust_said}; {e2e_said}"


def reclaim_crashes() -> tuple[bool, str]:
    """Each stop point and the refusal beside a serving process, on both
    compositions; the conformance cases for a baseline and a deleted prefix
    on both logs."""
    held = True
    said = []
    for composition in COMPOSITIONS:
        run = e2e_files(["test_reclaim_line.py"], composition)
        stopped = {
            name: value
            for name, value in outcomes_of(run).items()
            if name.startswith(
                ("test_a_reclaim_stopped_between_steps", "test_a_reclaim_is_refused")
            )
        }
        passed = sum(1 for value in stopped.values() if value == "PASSED")
        held = held and run.returncode == 0 and passed >= 2 and passed == len(stopped)
        said.append(f"{composition}: {passed} of {len(stopped)} stop and refusal cases pass")
    ports_held, ports_said = cargo_test(
        ["-p", "engram-store-fs", "--test", "lease", "-p", "engram-store-sqlite", "--test", "ports"]
    )
    return held and ports_held, "; ".join(said) + f"; {ports_said}"


RETIREMENT = "test_a_reclaim_retires_an_older_format_and_lets_erasure_be_declared"


def retirement() -> tuple[bool, str]:
    """Every reclaim case on both compositions, and the retirement on the
    third run's data root passing in this run, not only once on record. That
    data root is the file backend's, so the case passes on the file
    composition and is skipped on another."""
    held = True
    said = []
    for composition in COMPOSITIONS:
        run = e2e_files(["test_reclaim_line.py"], composition)
        outcomes = outcomes_of(run)
        passed = sum(1 for value in outcomes.values() if value == "PASSED")
        failed = sorted(
            name for name, value in outcomes.items() if value not in ("PASSED", "SKIPPED")
        )
        retired = outcomes.get(RETIREMENT)
        if retired is None and any(
            file.endswith("test_reclaim_line.py")
            for file, _ in seventh.SKIPPED_AT.findall(run.stdout)
        ):
            retired = "SKIPPED"
        retired = retired or "missing"
        wanted = "PASSED" if composition == "file" else "SKIPPED"
        held = held and run.returncode == 0 and not failed and retired == wanted
        said.append(
            f"{composition}: {passed} pass, not passing: {failed or 'none'}; "
            f"the retirement on the third run's data root {retired}"
        )
    return held, "; ".join(said)


def backup_and_restore() -> tuple[bool, str]:
    return lines_on_both(["test_backup_line.py"])


def verify_and_export() -> tuple[bool, str]:
    """C20: verify beside a serving process and one-way export matching the face,
    on both compositions."""
    held = True
    said = []
    for composition in COMPOSITIONS:
        run = e2e_files(["test_backup_line.py"], composition)
        outcomes = outcomes_of(run)
        verify = outcomes.get("test_verify_passes_beside_the_service_and_names_a_missing_original")
        exported = outcomes.get(
            "test_export_writes_readable_files_matching_the_face_without_erased_items"
        )
        held = held and verify == "PASSED" and exported == "PASSED"
        said.append(f"{composition}: verify {verify}, export {exported}")
    return held, "; ".join(said)


def unreferenced_bytes() -> tuple[bool, str]:
    """C21: blob listing conformance and reclaim sweeping unreferenced runs
    and expired uncommitted uploads on both compositions."""
    port_held, port_said = cargo_test(["-p", "engram-store-fs", "--test", "blob_port"])
    held = port_held
    said = [port_said]
    for composition in COMPOSITIONS:
        run = e2e_files(["test_reclaim_line.py"], composition)
        outcome = outcomes_of(run).get(
            "test_reclaim_sweeps_unreferenced_bytes_and_keeps_referenced_ones"
        )
        held = held and outcome == "PASSED"
        said.append(f"{composition}: sweep {outcome}")
    return held, "; ".join(said)


def real_agent_expired(out: pathlib.Path | None) -> tuple[bool, str]:
    """C22: a real agent after a reclaim reports that earlier versions are no
    longer kept without fabricating them, and accurately states the current text."""
    command = [sys.executable, "scripts/agent_acceptance.py", "--scenario", "expired"]
    if out is not None:
        command += ["--out", str(out)]
    run = seventh.ran(command, seconds=3 * 3600)
    lines = [line for line in run.stdout.splitlines() if line.startswith("expired")]
    judges = seventh.ran(
        ["uv", "run", "pytest", "tests/unit/test_agent_judge.py", "-q"], seconds=600
    )
    return run.returncode == 0 and judges.returncode == 0, (
        " | ".join(line[:220] for line in lines) or run.stdout[-300:]
    ) + f"; judge controls exit {judges.returncode}"


# --- C23 to C25: the face across the runs, the static checks, the readings ----------------

# The first acceptance run as it was recorded when it was merged: every
# criterion's verdict, which this run must reach again on the final head.
FIRST_RUN = EVIDENCE / "int1-final3-full-tee.log"
VERDICT = re.compile(r"^(C\d+)\s+(PASS|FAIL|NOT RUN)\b", re.M)


def verdict_of(name: str) -> str:
    """What this run said of a criterion that ran before the one asking."""
    if name in FAILURES:
        return "FAIL"
    if name in NOT_RUN:
        return "NOT RUN"
    return "PASS"


def across_runs(first: list[str]) -> tuple[bool, str]:
    """The differential histories, the earliest readable position after a
    reclaim, and the first acceptance run's verdicts reached again here."""
    differential, differential_said = cargo_test(
        [
            "-p",
            "engram-data",
            "--test",
            "differential",
            "--test",
            "differential_edits",
            "--test",
            "differential_governance",
            "--test",
            "differential_lifecycle",
        ]
    )
    earliest = True
    said = []
    for composition in COMPOSITIONS:
        run = e2e_files(["test_reclaim_line.py"], composition)
        outcome = outcomes_of(run).get("test_a_reclaim_shortens_the_log_and_keeps_what_is_promised")
        earliest = earliest and outcome == "PASSED"
        said.append(f"{composition}: describe's earliest before and after a reclaim {outcome}")
    recorded = dict(VERDICT.findall(FIRST_RUN.read_text(encoding="utf-8")))
    then = [f"{name}:{recorded.get(name, 'missing')}" for name in first]
    now = [f"{name}:{verdict_of(name)}" for name in first]
    same = then == now
    return differential and earliest and same, (
        f"{differential_said}; {'; '.join(said)}; the first acceptance run on this head: "
        f"{' '.join(now)}; as recorded at its merge: {'the same' if same else ' '.join(then)}"
    )


CONTROLS = ("aes-gcm-elsewhere", "aes-kw-elsewhere", "master-key-elsewhere")


def static_checks() -> tuple[bool, str]:
    """Tier t1 with its five access rules, and each new rule seen red."""
    t1 = seventh.ran([sys.executable, "scripts/check.py", "--tier", "t1"], seconds=1800)
    access = seventh.ran([sys.executable, "scripts/check_access.py"])
    rules = re.findall(r"^(PASS|FAIL)\s+(\S+)", access.stdout, re.M)
    controls = seventh.ran([sys.executable, "scripts/check_negative_controls.py"], seconds=1800)
    red = [
        name
        for name in CONTROLS
        if re.search(rf"^PASS\s+{re.escape(name)}\b", controls.stdout, re.M) is None
    ]
    held = (
        t1.returncode == 0
        and access.returncode == 0
        and {"cipher-in-data", "master-key-in-data"} <= {label for _, label in rules}
        and controls.returncode == 0
        and not red
    )
    return held, (
        f"check.py --tier t1 exit {t1.returncode}; check_access: "
        f"{' '.join(f'{label}:{verdict}' for verdict, label in rules)}; negative controls exit "
        f"{controls.returncode}, not seen red: {red or 'none'}"
    )


READINGS = [
    EVIDENCE / "int1-mutants.md",
    EVIDENCE / "int1-quality.txt",
    EVIDENCE / "int2-mutants.md",
    EVIDENCE / "int2-quality.txt",
]
PLAN = REPO / "tmp" / "longrun-line" / "plan.md"
# The slices that write code; the base line and the gate before them have no
# second round to account for.
# The plan's headings and checklist items end their label in a full-width colon.
COLON = "\uff1a"
SLICES_WITH_CODE = [f"{number:02d}" for number in range(2, 14)]


def readings() -> tuple[bool, str]:
    """Each integration's readings and mutation dispositions on file, with no
    survivor left open; each slice's second round accounted for."""
    missing = [path.name for path in READINGS if not path.is_file()]
    open_rows = [
        path.name
        for path in READINGS
        if path.is_file()
        and re.search(r"\|\s*(?:待处置|open)\s*\|", path.read_text(encoding="utf-8"))
    ]
    plan = PLAN.read_text(encoding="utf-8") if PLAN.is_file() else ""
    unaccounted = []
    for slice_number in SLICES_WITH_CODE:
        heading = re.search(rf"^### {slice_number}{COLON}", plan, re.M)
        if heading is None:
            unaccounted.append(slice_number)
            continue
        following = re.search(rf"^### \d\d{COLON}", plan[heading.end() :], re.M)
        end = heading.end() + following.start() if following else len(plan)
        body = plan[heading.end() : end]
        if re.search(rf"^- \[x\] 做好一轮{COLON}", body, re.M) is None:
            unaccounted.append(slice_number)
    held = not missing and not open_rows and not unaccounted
    return held, (
        f"missing: {missing or 'none'}; survivors not disposed of in: {open_rows or 'none'}; "
        f"slices whose second round is not accounted for: {unaccounted or 'none'}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Acceptance of the eleventh run.")
    parser.add_argument("--with-host", type=pathlib.Path, help="an omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run the real agent criteria")
    parser.add_argument(
        "--agent-out", type=pathlib.Path, help="where the real agent criteria keep transcripts"
    )
    parser.add_argument("--only", help="comma-separated criteria to run, for example C14")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        if wanted("C1"):
            criterion("C1", lambda: earlier_runs(host, arguments.with_agent))
        if wanted("C2"):
            criterion("C2", supply_chain)
        if wanted("C3"):
            criterion("C3", lambda: key_role(root))
        if wanted("C4"):
            criterion("C4", master_key)
        if wanted("C5"):
            criterion("C5", no_plaintext)
        if wanted("C6"):
            criterion("C6", encrypted_content)
        if wanted("C7"):
            criterion("C7", erasure_decision)
        if wanted("C8"):
            criterion("C8", erasure_total)
        if wanted("C9"):
            criterion("C9", erasure_replay)
        if wanted("C10"):
            criterion("C10", policy_answers)
        if wanted("C11"):
            criterion("C11", rotation)
        if wanted("C12"):
            criterion("C12", face)
        if wanted("C13"):
            if arguments.with_agent:
                criterion("C13", lambda: real_agent(arguments.agent_out))
            else:
                not_run("C13", "real agent sessions run only with --with-agent")
        if wanted("C14"):
            criterion("C14", write_cost)
        if wanted("C15"):
            criterion("C15", maintenance)
        if wanted("C16"):
            criterion("C16", reclaim)
        if wanted("C17"):
            criterion("C17", reclaim_crashes)
        if wanted("C18"):
            criterion("C18", retirement)
        if wanted("C19"):
            criterion("C19", backup_and_restore)
        if wanted("C20"):
            criterion("C20", verify_and_export)
        if wanted("C21"):
            criterion("C21", unreferenced_bytes)
        if wanted("C22"):
            if arguments.with_agent:
                criterion("C22", lambda: real_agent_expired(arguments.agent_out))
            else:
                not_run("C22", "real agent sessions run only with --with-agent")
        if wanted("C23"):
            first = CRITERIA[:14]
            if all(wanted(name) for name in first):
                criterion("C23", lambda: across_runs(first))
            else:
                not_run("C23", "it compares C1 to C14 of the same run; run them together")
        if wanted("C24"):
            criterion("C24", static_checks)
        if wanted("C25"):
            criterion("C25", readings)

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
    print("all eleventh-run acceptance criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
