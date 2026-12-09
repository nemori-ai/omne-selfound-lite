#!/usr/bin/env python3
"""End-to-end acceptance for the sixth run: storage ports and composition.

Every criterion runs against real daemons on real files over real HTTP and
prints one PASS, FAIL or NOT RUN line with the evidence that decided it.
A criterion this script does not implement yet prints NOT RUN: it is never
counted as passing.

    C1   behaviour is unchanged: the five earlier acceptance scripts, not a
         character changed, reach the verdicts they reached on the start commit
    C2   a commit costs the same however much is stored
    C3   a slow write does not hold up a read on another connection
    C6   a process killed between the log append and the state apply comes
         back with that write readable
    C7   writes that arrive together all land, at positions in a row
    C13  a data directory an earlier program wrote reads back as recorded

Usage:
    python3 scripts/acceptance_sixth_slice.py
    python3 scripts/acceptance_sixth_slice.py --with-host <omne-harness-lite checkout>
    python3 scripts/acceptance_sixth_slice.py --only C3,C13

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.
"""

from __future__ import annotations

import argparse
import contextlib
import http.client
import json
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    FIXTURES,
    OLD_DIRECTORIES,
    Daemon,
    Mcp,
    build_binary,
    log_digests,
    replay_recorded_reads,
)

FAILURES: list[str] = []
NOT_RUN: list[str] = []

# What each earlier script printed on the start commit of this run
# (`main`@c71bfff), criterion by criterion in print order, and how it exited.
# The fifth script's host segment needs a model credential the host does not
# have, so two of its lines are NOT RUN and it exits 3: that is the baseline,
# and C1 holds when the same lines come out again.
VERDICT = re.compile(r"^(C\d+) +(PASS|FAIL|NOT RUN)\b", re.MULTILINE)
EARLIER: list[tuple[str, int, str]] = [
    (
        "acceptance_first_slice.py",
        0,
        "C1 C2 C3 C4 C5 C7 C8 C9 C10 C11 C12 C13 C6",
    ),
    (
        "acceptance_second_slice.py",
        0,
        "C1 C2 C3 C4 C5 C6 C7 C8 C10 C12 C13 C14",
    ),
    (
        "acceptance_third_slice.py",
        0,
        "C1 C2 C3 C4 C5 C6 C7 C8 C9 C10 C11 C14 C15 C12 C13 C16",
    ),
    (
        "acceptance_fourth_slice.py",
        0,
        "C2 C3 C5 C6 C7 C8 C9 C11 C12 C13 C4 C10 C11 C11 C16",
    ),
]
FIFTH = "acceptance_fifth_slice.py"
FIFTH_PASSES = "C18 C19 C20 C21 C22 C21 C23"
FIFTH_WITHOUT_HOST = f"{FIFTH_PASSES} C24:NOT RUN C26:NOT RUN C27"
FIFTH_WITH_HOST = f"{FIFTH_PASSES} C24 C24:NOT RUN C26:NOT RUN C27"

# C3: the two loads the baseline could not serve reads under.
# Compositions this script runs the per-composition criteria on, by name and
# the environment that selects them, and the ones not built yet.
COMPOSITIONS: list[tuple[str, dict[str, str]]] = [("file", {})]
UNBUILT_COMPOSITIONS = ["sqlite"]

SCALES = (250, 1000, 2500)
TIMED_WRITES = 50
COST_LIMIT = 2.0
CRASH_SEED = 20
AT_ONCE = 32
RATE_CLIENTS = 4
RATE_SECONDS = 3.0
SEEDED_ITEMS = 1000
READ_SECONDS = 6.0
IDLE_SECONDS = 2.0
SLOWDOWN_LIMIT = 5.0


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


# --- C1: the earlier scripts, unchanged ---------------------------------------


def verdicts(output: str) -> str:
    """The verdict lines of a script's output: passes by name, the rest marked."""
    return " ".join(
        name if verdict == "PASS" else f"{name}:{verdict}"
        for name, verdict in VERDICT.findall(output)
    )


def unchanged_since_start(script: str) -> bool:
    """Whether a script is byte for byte the one the start commit holds."""
    diff = subprocess.run(
        ["git", "diff", "--quiet", "c71bfff", "--", f"scripts/{script}"],
        cwd=REPO,
        check=False,
    )
    return diff.returncode == 0


def earlier_scripts(host: pathlib.Path | None) -> tuple[bool, str]:
    expected = [*EARLIER]
    arguments: dict[str, list[str]] = {}
    if host is None:
        expected.append((FIFTH, 3, FIFTH_WITHOUT_HOST))
    else:
        expected.append((FIFTH, 3, FIFTH_WITH_HOST))
        arguments[FIFTH] = ["--with-host", str(host)]
    problems = []
    passes = 0
    for script, code, lines in expected:
        if not unchanged_since_start(script):
            problems.append(f"{script} differs from the start commit")
            continue
        run = subprocess.run(
            [sys.executable, str(REPO / "scripts" / script), *arguments.get(script, [])],
            capture_output=True,
            text=True,
            check=False,
            cwd=REPO,
        )
        said = verdicts(run.stdout)
        passes += sum(1 for word in said.split() if ":" not in word)
        if run.returncode != code or said != lines:
            problems.append(f"{script} exit {run.returncode} (baseline {code}): {said}")
    if problems:
        return False, "; ".join(problems)
    segment = "with the host segment" if host is not None else "without the host segment"
    return True, (
        f"five scripts unchanged since c71bfff, {segment}: {passes} PASS lines, the fifth "
        "exits 3 with C24 (a write through the host) and C26 NOT RUN, as on the start commit"
    )


# --- C3: a slow write does not hold up a read ---------------------------------


def percentile(samples: list[float], quantile: float) -> float:
    ordered = sorted(samples)
    return ordered[int((len(ordered) - 1) * quantile)]


def timed_reads(address: str, seconds: float) -> list[float]:
    """By-path reads on one connection for `seconds`; each sample in milliseconds."""
    client = Mcp(address)
    samples = []
    until = time.perf_counter() + seconds
    while time.perf_counter() < until:
        started = time.perf_counter()
        # The client gives up after ten seconds; the sample records that wait.
        with contextlib.suppress(TimeoutError):
            client.call("text_read", {"path": "seed/0001.md"})
        samples.append((time.perf_counter() - started) * 1e3)
    return samples


def reads_under_writes(
    root: pathlib.Path, writers: int, size: int, env: dict[str, str]
) -> tuple[float, float, int, int]:
    """(idle p95, busy p95, busy reads, writes landed) with `writers` connections writing."""
    daemon = Daemon(root, extra_env=env)
    try:
        seed = Mcp(daemon.address)
        for index in range(SEEDED_ITEMS):
            seed.call(
                "text_write", {"path": f"seed/{index:04d}.md", "body": f"{index} " + "x" * 1000}
            )
        idle = timed_reads(daemon.address, IDLE_SECONDS)
        stop = threading.Event()
        landed = [0] * writers

        def keep_writing(slot: int) -> None:
            client = Mcp(daemon.address)
            body = "y" * size
            while not stop.is_set():
                try:
                    client.call(
                        "text_write", {"path": f"big/{slot}.md", "body": f"{body}{landed[slot]}"}
                    )
                except TimeoutError:
                    continue
                landed[slot] += 1

        threads = [threading.Thread(target=keep_writing, args=(slot,)) for slot in range(writers)]
        for thread in threads:
            thread.start()
        time.sleep(0.5)
        busy = timed_reads(daemon.address, READ_SECONDS)
        stop.set()
        for thread in threads:
            thread.join()
    finally:
        daemon.stop()
    return percentile(idle, 0.95), percentile(busy, 0.95), len(busy), sum(landed)


def slow_writes_do_not_hold_up_reads(root: pathlib.Path) -> tuple[bool, str]:
    loads = [
        ("24 connections writing 64 KiB", 24, 65_536, {}),
        (
            "one worker thread, one connection writing 1 KiB",
            1,
            1_024,
            {"TOKIO_WORKER_THREADS": "1"},
        ),
    ]
    holds = True
    said = []
    for index, (label, writers, size, env) in enumerate(loads):
        idle, busy, reads, landed = reads_under_writes(root / f"c3-{index}", writers, size, env)
        ratio = busy / idle
        # A load under which nothing was written proves nothing about writes.
        holds = holds and ratio <= SLOWDOWN_LIMIT and landed > 0
        said.append(
            f"{label}: read p95 {busy:.2f} ms over {reads} reads against {idle:.2f} ms idle "
            f"(x{ratio:.1f}), {landed} writes landed meanwhile"
        )
    return holds, f"{SEEDED_ITEMS} items stored; " + "; ".join(
        said
    ) + f"; limit x{SLOWDOWN_LIMIT:g}"


# --- C2: commit cost against what is stored -----------------------------------


def resident_mb(pid: int) -> float:
    listed = subprocess.run(
        ["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True, check=True
    )
    return int(listed.stdout.strip()) / 1024


def commit_cost(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    """The median time of one write once 250, 1,000 and 2,500 texts are stored.

    The keyword index is off, as it was when the start commit was measured
    (52, 230 and 601 ms): it adds the same cost to every commit at any size,
    which would hide the growth this criterion is about.
    """
    body = ("The ingestion service moved to the new queue this week. " * 18)[:1000] + "\n"
    daemon = Daemon(root, extra_env={**env, "ENGRAM_KEYWORD_INDEX": "off"})
    medians: list[float] = []
    said = []
    try:
        client = Mcp(daemon.address)
        written = 0
        for scale in SCALES:
            while written < scale:
                client.call("text_write", {"path": f"notes/{written:06d}.md", "body": body})
                written += 1
            samples = []
            for _ in range(TIMED_WRITES):
                started = time.perf_counter()
                client.call("text_write", {"path": f"notes/{written:06d}.md", "body": body})
                samples.append((time.perf_counter() - started) * 1000)
                written += 1
            medians.append(statistics.median(samples))
            said.append(
                f"{scale} stored: {medians[-1]:.1f} ms, {resident_mb(daemon.process.pid):.0f} MB"
            )
    finally:
        daemon.stop()
    ratio = medians[-1] / medians[0]
    return ratio <= COST_LIMIT, (
        f"keyword index off; median of {TIMED_WRITES} writes of 1 KB and resident memory at "
        + "; ".join(said)
        + f"; {SCALES[-1]} against {SCALES[0]}: x{ratio:.2f}, limit x{COST_LIMIT:g}"
    )


# --- C6: killed between the append and the apply ------------------------------


def log_positions(root: pathlib.Path) -> list[int]:
    log = root / "tenant-a" / "log.jsonl"
    return [json.loads(line)["position"] for line in log.read_text().splitlines()]


def killed_after_append(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    """Kill the process while a write is in the log and not in the state."""
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        for index in range(CRASH_SEED):
            client.call("text_write", {"path": f"seed/{index:02d}.md", "body": f"seed {index}"})
    finally:
        daemon.stop()

    # A debug build stops for good right after the append when told to.
    held = Daemon(root, extra_env={**env, "ENGRAM_CRASH_AT": "after_append"})
    try:
        lost = {"path": "crash/written.md", "body": "in the log when the process died"}

        def write_and_never_hear() -> None:
            with contextlib.suppress(OSError, http.client.HTTPException, RuntimeError):
                Mcp(held.address).call("text_write", lost)

        writer = threading.Thread(target=write_and_never_hear)
        writer.start()
        deadline = time.monotonic() + 10
        while len(log_positions(root)) <= CRASH_SEED and time.monotonic() < deadline:
            time.sleep(0.01)
        appended = len(log_positions(root)) == CRASH_SEED + 1
        # The state has not taken the record: a read does not find the text.
        unseen = Mcp(held.address).call("text_read", {"path": lost["path"]})
        held.process.kill()
        held.process.wait()
        writer.join()
    finally:
        held.stop()

    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        read = client.call("text_read", {"path": lost["path"]})
        after = client.call("text_write", {"path": "crash/after.md", "body": "the next write"})
    finally:
        daemon.stop()
    positions = log_positions(root)
    holds = (
        appended
        and unseen.get("outcome") == "not_found"
        and read.get("outcome") == "served"
        and read["item"]["body"] == lost["body"]
        and read["position"] == CRASH_SEED + 1
        and after.get("outcome") == "applied"
        and after["receipt"]["position"] == CRASH_SEED + 2
        and positions == list(range(1, CRASH_SEED + 3))
    )
    return holds, (
        f"after {CRASH_SEED} writes, one more reached the log (appended {appended}) and the "
        f"process was killed before the state took it (read then: {unseen.get('outcome')}); "
        f"restarted, it reads {read.get('outcome')} at position {read.get('position')}; the "
        f"next write is {after.get('outcome')} at position "
        f"{after.get('receipt', {}).get('position')}; log positions 1..{len(positions)} "
        f"contiguous {positions == list(range(1, len(positions) + 1))}"
    )


def per_composition(
    name: str, root: pathlib.Path, body: Callable[[pathlib.Path, dict[str, str]], tuple[bool, str]]
) -> None:
    """Run a criterion on each composition that exists; the rest are not run."""
    for composition, env in COMPOSITIONS:

        def on_this(composition: str = composition, env: dict[str, str] = env) -> tuple[bool, str]:
            holds, detail = body(root / f"{name.lower()}-{composition}", env)
            return holds, f"{composition} composition: {detail}"

        criterion(name, on_this)
    for composition in UNBUILT_COMPOSITIONS:
        not_run(name, f"the {composition} composition is not built yet")


# --- C7: writes that arrive together ------------------------------------------


def writes_at_once(root: pathlib.Path) -> tuple[bool, str]:
    """32 connections each send one write at the same moment."""
    daemon = Daemon(root)
    try:
        clients = [Mcp(daemon.address) for _ in range(AT_ONCE)]
        start = threading.Barrier(AT_ONCE)
        answers: list[dict] = [{} for _ in range(AT_ONCE)]

        def write_once(slot: int) -> None:
            start.wait()
            answers[slot] = clients[slot].call(
                "text_write", {"path": f"together/{slot:02d}.md", "body": f"write {slot}"}
            )

        threads = [threading.Thread(target=write_once, args=(slot,)) for slot in range(AT_ONCE)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        applied = [answer for answer in answers if answer.get("outcome") == "applied"]
        positions = sorted(answer["receipt"]["position"] for answer in applied)
        items = {answer["receipt"]["item_id"] for answer in applied}

        # How many writes a few clients get through, for the record.
        stop = time.monotonic() + RATE_SECONDS
        landed = [0] * RATE_CLIENTS

        def keep_writing(slot: int) -> None:
            while time.monotonic() < stop:
                clients[slot].call(
                    "text_write", {"path": f"rate/{slot}.md", "body": f"{landed[slot]}"}
                )
                landed[slot] += 1

        threads = [
            threading.Thread(target=keep_writing, args=(slot,)) for slot in range(RATE_CLIENTS)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
    finally:
        daemon.stop()
    logged = log_positions(root)
    holds = (
        len(applied) == AT_ONCE
        and positions == list(range(1, AT_ONCE + 1))
        and len(items) == AT_ONCE
        and logged == list(range(1, len(logged) + 1))
    )
    return holds, (
        f"{AT_ONCE} connections wrote at once: {len(applied)} applied, positions "
        f"{positions[0] if positions else None}..{positions[-1] if positions else None} "
        f"in a row {positions == list(range(1, AT_ONCE + 1))}, {len(items)} receipts with their "
        f"own item; then {RATE_CLIENTS} clients landed {sum(landed)} writes in "
        f"{RATE_SECONDS:g} s ({sum(landed) / RATE_SECONDS:.0f} per second; the start commit "
        f"did 11); log positions 1..{len(logged)} contiguous; file composition"
    )


# --- C13: old data directories ------------------------------------------------


def old_directories_read_back(root: pathlib.Path) -> tuple[bool, str]:
    holds = True
    said = []
    for name in OLD_DIRECTORIES:
        fixture = FIXTURES / name
        data = root / f"c13-{name}"
        shutil.copytree(fixture / "data", data)
        recorded = json.loads((fixture / "digests.json").read_text())["log_sha256"]
        reads = json.loads((fixture / "reads.json").read_text())
        daemon = Daemon(data)
        try:
            differences = replay_recorded_reads(daemon.address, reads)
        finally:
            daemon.stop()
        unchanged = log_digests(data) == recorded
        holds = holds and not differences and unchanged and len(reads) >= 50
        said.append(
            f"{name}: {len(reads) - len(differences)} of {len(reads)} recorded reads answer the "
            f"same, log bytes unchanged {unchanged}"
            + (f", first difference {differences[0]}" if differences else "")
        )
    return holds, "; ".join(said) + "; file composition (the SQLite composition is not built yet)"


PENDING = {
    "C4": "port conformance on both backends: slice 04",
    "C5": "the same answers on both compositions: slice 04",
    "C8": "a request that hangs up: run `uv run pytest tests/e2e/test_storage_line.py -q`",
    "C9": "compositions and their refusals: slice 05",
    "C10": "a self-description that names providers: slice 05",
    "C11": "two processes and the lease: slice 06",
    "C12": "chunked upload: slice 07",
    "C14": "the materialized directory: slice 08",
    "C15": "readings on record: slice 09",
}


def main() -> int:
    parser = argparse.ArgumentParser(description="Sixth-run acceptance.")
    parser.add_argument("--with-host", type=pathlib.Path, help="a built omne-harness-lite checkout")
    parser.add_argument("--only", help="comma-separated criteria to run, for example C3,C13")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None
    host = arguments.with_host.resolve() if arguments.with_host is not None else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        if wanted("C1"):
            criterion("C1", lambda: earlier_scripts(host))
        if wanted("C2"):
            per_composition("C2", root, commit_cost)
        if wanted("C3"):
            criterion("C3", lambda: slow_writes_do_not_hold_up_reads(root))
        if wanted("C6"):
            per_composition("C6", root, killed_after_append)
        if wanted("C7"):
            criterion("C7", lambda: writes_at_once(root / "c7"))
        if wanted("C13"):
            criterion("C13", lambda: old_directories_read_back(root))
    for name, reason in PENDING.items():
        if wanted(name):
            not_run(name, f"not built yet: {reason}")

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
    print("all sixth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
