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
    C4   every backend runs, for each role it takes, every case of that
         role's conformance suite
    C5   the same calls on the file and the SQLite composition answer every
         read the same, and the end-to-end suite passes on SQLite
    C6   a process killed between the log append and the state apply comes
         back with that write readable
    C7   writes that arrive together all land, at positions in a row
    C8   a write whose caller hangs up is committed whole or not at all
    C9   a composition file is what the process is assembled from, and one
         that is not valid stops it with the rule it breaks
    C10  describe names the backends that serve, and what it says is
         unsupported is refused
    C11  on SQLite a second process serves reads only, takes over when the
         writer is gone, and a writer held up past its lease writes nothing;
         on files a second process does not serve
    C12  a 100 MiB object is sent in parts, goes on after an interruption,
         and nothing of it can be read or referred to before it is complete
    C13  a data directory an earlier program wrote reads back as recorded,
         started as it is and imported into SQLite
    C14  the file backend keeps each text as a file at its path; a path that
         cannot be a file name is listed instead; the copy is rebuilt from
         the log, and a file changed by hand is reported and changes no read
    C15  the readings on record: what a restart costs after 2,500 writes;
         the structural readings and the mutation runs are separate commands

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
import hashlib
import http.client
import json
import os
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

import processes  # noqa: E402  # pyright: ignore[reportMissingImports]
import uploads  # noqa: E402  # pyright: ignore[reportMissingImports]
from support import (  # noqa: E402  # pyright: ignore[reportMissingImports]
    BINARY,
    FIXTURES,
    OLD_DIRECTORIES,
    TOKENS,
    Daemon,
    Mcp,
    build_binary,
    composition_env,
    log_digests,
    replay_recorded_reads,
    without_address,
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
# The compositions the per-composition criteria run on, by the name
# `tests/e2e/support.py` knows them under.
COMPOSITIONS = ["file", "sqlite"]

SCALES = (250, 1000, 2500)
TIMED_WRITES = 50
TIMED_BLOCKS = 5
COST_LIMIT = 2.0
CRASH_SEED = 20
AT_ONCE = 32
RATE_CLIENTS = 4
RATE_SECONDS = 10.0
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


# The two things an earlier script may change, both lists the face grows by
# adding. First, how many tools it expects the face to list.
TOOL_COUNT = re.compile(r"len\((?:tools|listed|host_names)\) == \d+")
# The list of access paths a script expects `describe` to give, in order.
# Later runs add paths after the ones the start commit names.
ACCESS_PATH_LIST = re.compile(r"^ACCESS_PATHS = \[\n((?:    \"[a-z_]+\",\n)+)\]\n", re.MULTILINE)


# Lines a later run changed because a commitment of its own reaches them, by
# script: each the text the start commit has and the text that stands now.
# The ninth run records what kind of party made a change and the party it
# acted for, so a history entry may carry `actor_kind` and `on_behalf_of`;
# `describe` tells the caller more than its tenant, subject and verbs; and
# the tools that run adds come after `describe`, which stays the 22nd.
# The tenth run gives the keyword index a domain and so a new rule: the
# directory the third run wrote is rebuilt under `passages-v3`; the eleventh
# gives a passage the place it was written at, and so `passages-v4`.
HISTORY_KEYS = (
    '        keys = {"version", "position", "change", "path", "initiated_by", "intent", '
    '"occurred_at"}\n'
)
CHANGED_LINES: dict[str, list[tuple[str, str]]] = {
    "acceptance_third_slice.py": [
        (HISTORY_KEYS, HISTORY_KEYS + '        kinds = {"actor_kind", "on_behalf_of"}\n'),
        (
            '            and all(set(entry) == keys for entry in history["entries"])\n',
            "            and all(keys <= set(entry) <= keys | kinds "
            'for entry in history["entries"])\n',
        ),
    ],
    "acceptance_fourth_slice.py": [
        (
            '            and "passages-v2" in json.loads(meta.read_text())["payload"]\n',
            '            and "passages-v4" in json.loads(meta.read_text())["payload"]\n',
        ),
    ],
    "acceptance_fifth_slice.py": [
        (
            '                of_a["caller"]\n',
            '                {key: of_a["caller"][key] '
            'for key in ("tenant", "subject", "verbs")}\n',
        ),
        (
            '                and listed[-1] == "describe"\n',
            '                and listed[22] == "describe"\n',
        ),
        (
            'f"{len(listed)} tools, the new one {listed[-1]}; ',
            'f"{len(listed)} tools, the new one {listed[22]}; ',
        ),
    ],
}


def without_grown_lists(text: str) -> tuple[str, list[str]]:
    """A script with the two things a later run may extend taken out: the
    tool count, and the access paths. The paths are returned beside it."""
    found = ACCESS_PATH_LIST.search(text)
    paths = re.findall(r"[a-z_]+", found.group(1)) if found else []
    return TOOL_COUNT.sub("", ACCESS_PATH_LIST.sub("", text)), paths


def unchanged_since_start(script: str) -> bool:
    """Whether a script is the one the start commit holds, byte for byte but
    for the number of tools it expects the face to list, for access paths
    added after the ones it listed then, and for the lines in
    `CHANGED_LINES`, each found exactly once."""
    then = subprocess.run(
        ["git", "show", f"c71bfff:scripts/{script}"],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
    )
    now = (REPO / "scripts" / script).read_text(encoding="utf-8")
    for start, stands in CHANGED_LINES.get(script, []):
        if now.count(stands) != 1:
            return False
        now = now.replace(stands, start)
    was, paths_then = without_grown_lists(then.stdout)
    stands, paths_now = without_grown_lists(now)
    return then.returncode == 0 and was == stands and paths_now[: len(paths_then)] == paths_then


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
        "five scripts unchanged since c71bfff but for the tool count, added access paths "
        "and the lines later commitments reach, "
        f"{segment}: {passes} PASS lines, the fifth "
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


def index_off(root: pathlib.Path, env: dict[str, str]) -> dict[str, str]:
    """`env` for the same composition without its keyword side-band."""
    if "ENGRAM_COMPOSITION" not in env:
        return {**env, "ENGRAM_KEYWORD_INDEX": "off"}
    given = json.loads(pathlib.Path(env["ENGRAM_COMPOSITION"]).read_text(encoding="utf-8"))
    given["backends"] = [entry for entry in given["backends"] if entry["kind"] != "tantivy"]
    given["roles"]["sideband"] = []
    file = root.parent / f"{root.name}.no-index.json"
    file.write_text(json.dumps(given), encoding="utf-8")
    return {**env, "ENGRAM_COMPOSITION": str(file)}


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

    Every commit waits for the disk to sync, and on a machine that is doing
    other work the time of a sync rises several-fold for a second or two at
    a time: a file that does nothing but sync shows the same rises at the
    same moments. Such a rise only ever adds time. So each size is timed in
    several blocks and read at its least disturbed one; a cost that grows
    with what is stored raises every block of the larger size alike. All
    the blocks are printed.
    """
    body = ("The ingestion service moved to the new queue this week. " * 18)[:1000] + "\n"
    daemon = Daemon(root, extra_env=index_off(root, env))
    medians: list[float] = []
    said = []
    try:
        client = Mcp(daemon.address)
        written = 0
        for scale in SCALES:
            while written < scale:
                client.call("text_write", {"path": f"notes/{written:06d}.md", "body": body})
                written += 1
            blocks = []
            for _ in range(TIMED_BLOCKS):
                samples = []
                for _ in range(TIMED_WRITES):
                    started = time.perf_counter()
                    client.call("text_write", {"path": f"notes/{written:06d}.md", "body": body})
                    samples.append((time.perf_counter() - started) * 1000)
                    written += 1
                blocks.append(statistics.median(samples))
            medians.append(min(blocks))
            said.append(
                f"{scale} stored: {medians[-1]:.1f} ms (blocks "
                + ", ".join(f"{block:.1f}" for block in blocks)
                + f"), {resident_mb(daemon.process.pid):.0f} MB"
            )
    finally:
        daemon.stop()
    ratio = medians[-1] / medians[0]
    return ratio <= COST_LIMIT, (
        f"keyword index off; median of {TIMED_WRITES} writes of 1 KB, the lowest of "
        f"{TIMED_BLOCKS} blocks, and resident memory at "
        + "; ".join(said)
        + f"; {SCALES[-1]} against {SCALES[0]}: x{ratio:.2f}, limit x{COST_LIMIT:g}"
    )


# --- C6: killed between the append and the apply ------------------------------


def log_positions(root: pathlib.Path) -> list[int]:
    """The positions in tenant-a's log, read from where this data root keeps it."""
    composition = "sqlite" if (root / "engram.db").exists() else "file"
    return processes.stored_positions(root, composition)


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
        # A killed process cannot give its lease up. Where the lease is a
        # row in the log's own store it has to run out before the next
        # process writes; where it is a lock the system drops, it is free.
        next_write = {"path": "crash/after.md", "body": "the next write"}
        started = time.monotonic()
        bound = processes.takeover_bound(None)
        after = client.call("text_write", next_write)
        while after.get("code") == "not_writer" and time.monotonic() - started < bound:
            time.sleep(0.25)
            after = client.call("text_write", next_write)
        waited = time.monotonic() - started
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
        f"{after.get('receipt', {}).get('position')}, {waited:.1f} s after the restart (the "
        f"killed writer's lease may take up to {bound:.0f} s to be taken over); log positions "
        f"1..{len(positions)} "
        f"contiguous {positions == list(range(1, len(positions) + 1))}"
    )


def per_composition(
    name: str, root: pathlib.Path, body: Callable[[pathlib.Path, dict[str, str]], tuple[bool, str]]
) -> None:
    """Run a criterion on each composition."""
    for composition in COMPOSITIONS:
        data = root / f"{name.lower()}-{composition}"

        def on_this(composition: str = composition, data: pathlib.Path = data) -> tuple[bool, str]:
            data.mkdir(parents=True, exist_ok=True)
            holds, detail = body(data, composition_env(data, composition))
            return holds, f"{composition} composition: {detail}"

        criterion(name, on_this)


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


# --- C4: every backend runs its roles' conformance suites ---------------------

# Which roles each backend takes (the storage-backends page), and where its
# tests are.
BACKENDS = {
    "file": ("engram-store-fs", ["log", "lease", "state", "blob", "keys"]),
    "sqlite": ("engram-store-sqlite", ["log", "lease", "state", "keys"]),
    "tantivy": ("engram-index-tantivy", ["keyword"]),
    "data": ("engram-data", ["content"]),
}
SUITE_CASES = re.compile(r"\$mode;\s*(\w+);\s*\$new;\s*([^}]*)\}")
PASSED_TEST = re.compile(r"^test (?:\w+::)*(\w+) \.\.\. ok$", re.MULTILINE)


def suites() -> dict[str, list[str]]:
    """The cases of each suite, read from where the suites are declared."""
    declared = (REPO / "rust/crates/engram-conformance/src/lib.rs").read_text(encoding="utf-8")
    return {
        module: [case.strip() for case in cases.split(",") if case.strip()]
        for module, cases in SUITE_CASES.findall(declared)
    }


def conformance() -> tuple[bool, str]:
    """Each backend's tests ran every case of the suites of the roles it takes."""
    cases = suites()
    static = subprocess.run(
        [sys.executable, "scripts/check_conformance.py"],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
    )
    holds = static.returncode == 0 and all(len(cases.get(role, [])) >= 3 for role in cases)
    said = [f"static check exit {static.returncode}"]
    for backend, (package, roles) in BACKENDS.items():
        ran = subprocess.run(
            ["cargo", "test", "--manifest-path", "rust/Cargo.toml", "-p", package, "--tests"],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=False,
            timeout=1800,
        )
        passed = set(PASSED_TEST.findall(ran.stdout))
        counts = []
        for role in roles:
            wanted = cases.get(role, [])
            missing = [case for case in wanted if case not in passed]
            holds = holds and bool(wanted) and not missing
            counts.append(
                f"{role} {len(wanted) - len(missing)}/{len(wanted)}"
                + (f" (not run: {missing[0]})" if missing else "")
            )
        holds = holds and ran.returncode == 0
        said.append(f"{backend} backend (exit {ran.returncode}): " + ", ".join(counts))
    return holds, "; ".join(said)


# --- C8: a caller that hangs up -----------------------------------------------


def hang_ups() -> tuple[bool, str]:
    """The hang-up cases over HTTP on both compositions, and the one in the data plane."""
    holds = True
    said = []
    for composition in COMPOSITIONS:
        ran = subprocess.run(
            [
                *["uv", "run", "pytest", "tests/e2e/test_storage_line.py", "-q"],
                *["-k", "hangs_up", "-p", "no:cacheprovider"],
            ],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=False,
            env={**os.environ, "ENGRAM_E2E_COMPOSITION": composition},
            timeout=600,
        )
        counts = re.search(r"(\d+) passed", ran.stdout)
        passed = int(counts.group(1)) if counts else 0
        holds = holds and ran.returncode == 0 and passed == 2
        said.append(f"{composition} composition: {passed} of 2 hang-up cases pass")
    inside = subprocess.run(
        [
            *["cargo", "test", "--manifest-path", "rust/Cargo.toml", "-p", "engram-data"],
            *["--test", "writer", "a_caller_that_stops_waiting_does_not_take_its_batch_back"],
        ],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
        timeout=1800,
    )
    kept = "1 passed" in inside.stdout and inside.returncode == 0
    return holds and kept, (
        "a write whose client hangs up at once, and one that hangs up 30 ms into 1 MB: asked "
        "again under the same operation id, each has one version and one record; "
        + "; ".join(said)
        + f"; in the writer task a caller that stops waiting leaves its batch committed {kept}"
    )


# --- C5: the same calls on both compositions ----------------------------------


def upload(address: str, data: bytes) -> str:
    """Store media bytes through the content endpoint and give their digest."""
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    host, port = address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    try:
        connection.request(
            "PUT", f"/content/{digest}", body=data, headers={"Authorization": "Bearer token-a"}
        )
        response = connection.getresponse()
        response.read()
        assert response.status in (200, 201, 204), response.status
    finally:
        connection.close()
    return digest


# How many of the transcript's calls are writes; the rest are reads.
WRITES_IN_TRANSCRIPT = 12
WALL_CLOCK = re.compile(r'"occurred_at": "unix:\d+"')


def transcript(address: str) -> list[tuple[str, str]]:
    """One fixed series of writes, then every kind of read: (label, answer).

    Item ids are minted by each daemon, so they are replaced by the order
    they were minted in; the daemon's own address and the clock time it
    stamps on a write are replaced by fixed ones. What is left must be the
    same on every composition. `describe` leaves out the composition and
    the providers, which differ by design.
    """
    client = Mcp(address)
    minted: list[str] = []
    said: list[tuple[str, dict | list]] = []

    def write(label: str, tool: str, arguments: dict) -> dict:
        reply = client.call(tool, arguments)
        said.append((label, reply))
        item = reply.get("receipt", {}).get("item_id")
        if item is not None and item not in minted:
            minted.append(item)
        return reply

    def read(label: str, tool: str, arguments: dict) -> None:
        is_error, reply = client.call_raw(tool, arguments)
        said.append((label, {"is_error": is_error, "reply": reply}))

    alpha = write("write alpha", "text_write", {"path": "notes/alpha.md", "body": "Alpha.\n" * 3})
    write("overwrite alpha", "text_write", {"path": "notes/alpha.md", "body": "Alpha two."})
    write("append alpha", "text_append", {"path": "notes/alpha.md", "addition": " And more."})
    write(
        "stale base",
        "text_write",
        {"path": "notes/alpha.md", "body": "late", "based_on": 1},
    )
    beta = write("write beta", "text_write", {"path": "notes/beta.md", "body": "Beta needle."})
    picture = b"\x89PNG fake picture bytes for the comparison"
    digest = upload(address, picture)
    write(
        "register media",
        "media_write",
        {
            "path": "media/picture.png",
            "digest": digest,
            "size": len(picture),
            "media_type": "image/png",
        },
    )
    write("move beta", "item_move", {"from": "notes/beta.md", "to": "archive/beta.md"})
    write("write gamma", "text_write", {"path": "notes/gamma.md", "body": "Gamma needle."})
    write("delete gamma", "item_delete", {"path": "notes/gamma.md"})
    derived = write(
        "derived from alpha and beta",
        "text_write",
        {
            "path": "derived/summary.md",
            "body": "A summary with a needle.",
            "derived_from": {
                "kind": "summary",
                "processor": "acceptance",
                "sources": [
                    {"item_id": alpha["receipt"]["item_id"], "version": 2},
                    {"item_id": beta["receipt"]["item_id"], "version": 1},
                ],
            },
        },
    )
    write(
        "replay by operation id",
        "text_write",
        {"path": "notes/once.md", "body": "once", "operation_id": "op-once"},
    )
    write(
        "the same operation again",
        "text_write",
        {"path": "notes/once.md", "body": "once", "operation_id": "op-once"},
    )

    for path in ["notes/alpha.md", "archive/beta.md", "notes/beta.md", "notes/gamma.md"]:
        read(f"text at {path}", "text_read", {"path": path})
    for version in (1, 2, 3, 4):
        read(
            f"alpha at version {version}",
            "text_read",
            {"item_id": alpha["receipt"]["item_id"], "version": version},
        )
    read("alpha, bytes 0 to 4", "text_read", {"path": "notes/alpha.md", "start": 0, "end": 4})
    for arguments in (
        {},
        {"prefix": "notes/"},
        {"limit": 2},
        {"limit": 2, "cursor": "derived/summary.md"},
        {"kind": "media"},
    ):
        read(f"list {arguments}", "item_list", arguments)
    for path in ("notes/alpha.md", "archive/beta.md"):
        read(f"history of {path}", "item_history", {"path": path})
    read("history, one row", "item_history", {"path": "notes/alpha.md", "limit": 1})
    for direction in ("sources", "derived"):
        for item in (alpha, beta, derived):
            read(
                f"lineage {direction} of item {minted.index(item['receipt']['item_id'])}",
                "item_lineage",
                {"item_id": item["receipt"]["item_id"], "direction": direction},
            )
    for arguments in (
        {"query": "needle"},
        {"query": "needle", "mode": "literal"},
        {"query": "needle", "mode": "literal", "prefix": "archive/"},
        {"query": "Alpha", "mode": "literal", "origin": "original"},
        {"query": "nothing-has-this"},
    ):
        read(f"search {arguments}", "search", arguments)
    read("media stat", "media_stat", {"path": "media/picture.png"})
    read("media read", "media_read", {"path": "media/picture.png", "start": 0, "end": 3})
    described = client.call("describe", {})
    described.pop("composition")
    # The copies each composition keeps and the master key a data root
    # made for itself differ by design too, as the composition and the
    # providers do.
    described.pop("erasure", None)
    described.pop("keys", None)
    for path in described["access_paths"]:
        path.pop("provider", None)
    said.append(("describe", described))

    normalized = []
    for label, reply in said:
        text = json.dumps(without_address(reply) if isinstance(reply, dict) else reply)
        for number, item in enumerate(minted):
            text = text.replace(item, f"item-{number}")
        normalized.append((label, WALL_CLOCK.sub('"occurred_at": "then"', text)))
    return normalized


def suite_on_sqlite() -> tuple[bool, str]:
    """The end-to-end suite with every daemon on the SQLite composition."""
    ran = subprocess.run(
        ["uv", "run", "pytest", "tests/e2e", "-q", "-p", "no:cacheprovider"],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
        env={**os.environ, "ENGRAM_E2E_COMPOSITION": "sqlite"},
        timeout=1800,
    )
    counts = re.search(r"(\d+) passed(?:, (\d+) skipped)?", ran.stdout)
    skipped = re.search(r"(\d+) data_files test\(s\) skipped", ran.stdout)
    passed = int(counts.group(1)) if counts else 0
    marked = int(skipped.group(1)) if skipped else -1
    held = ran.returncode == 0 and passed > 0 and marked >= 0
    return held, (
        f"end-to-end suite on SQLite: exit {ran.returncode}, {passed} passed, "
        f"{marked} tests of the file backend's own files skipped"
    )


def same_answers_on_both(root: pathlib.Path) -> tuple[bool, str]:
    transcripts = {}
    for composition in COMPOSITIONS:
        data = root / f"c5-{composition}"
        data.mkdir(parents=True)
        daemon = Daemon(data, extra_env=composition_env(data, composition))
        try:
            transcripts[composition] = transcript(daemon.address)
        finally:
            daemon.stop()
    first, second = (transcripts[name] for name in COMPOSITIONS)
    assert len(first) == len(second), "the two daemons were sent the same calls"
    different = [label for index, (label, here) in enumerate(first) if here != second[index][1]]
    reads = len(first) - WRITES_IN_TRANSCRIPT
    suite_held, suite_said = suite_on_sqlite()
    return not different and len(first) >= 40 and suite_held, (
        f"{len(first)} calls ({reads} of them reads) sent to a daemon on each of "
        f"{' and '.join(COMPOSITIONS)}: {len(first) - len(different)} answer the same"
        + (f", first difference at `{different[0]}`" if different else "")
        + f"; {suite_said}"
    )


# --- C9, C10: the composition and what describe says of it -------------------


def engramd_once(
    root: pathlib.Path, env: dict[str, str], *arguments: str
) -> subprocess.CompletedProcess:
    full = {
        **os.environ,
        "ENGRAM_DATA_ROOT": str(root),
        "ENGRAM_BIND": "127.0.0.1:0",
        "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        **env,
    }
    return subprocess.run(
        [str(BINARY), *arguments], capture_output=True, text=True, env=full, check=False, timeout=30
    )


SQLITE = {"name": "main", "kind": "sqlite"}
FILES = {"name": "files", "kind": "file"}
# Every refusal of the composition table: what is wrong, and what the
# process must say.
INVALID: list[tuple[str, dict, list[str]]] = [
    (
        "an unknown kind",
        {"backends": [SQLITE, {"name": "odd", "kind": "parquet"}], "roles": {}},
        ["`odd`", "`parquet`"],
    ),
    (
        "a backend that is not listed",
        {"backends": [SQLITE], "roles": {"log": ["main"], "state": ["nowhere"]}},
        ["state role", "`nowhere`"],
    ),
    ("no log", {"backends": [SQLITE], "roles": {"state": ["main"]}}, ["log role"]),
    (
        "two logs",
        {"backends": [SQLITE, FILES], "roles": {"log": ["main", "files"], "state": ["main"]}},
        ["log role", "main, files"],
    ),
    ("no state", {"backends": [SQLITE], "roles": {"log": ["main"]}}, ["state role"]),
    (
        "two states",
        {"backends": [SQLITE, FILES], "roles": {"log": ["main"], "state": ["main", "files"]}},
        ["state role", "main, files"],
    ),
    (
        "two content authorities",
        {
            "backends": [SQLITE, FILES, {"name": "more", "kind": "file"}],
            "roles": {"log": ["main"], "state": ["main"], "content": ["files", "more"]},
        },
        ["content role", "files, more"],
    ),
    (
        "a role outside the backend's declaration",
        {
            "backends": [SQLITE, FILES],
            "roles": {"log": ["main"], "state": ["main"], "content": ["main"]},
        },
        ["`main`", "content role"],
    ),
]


def compositions_take_effect_or_stop(root: pathlib.Path) -> tuple[bool, str]:
    holds = True
    said = []
    # No composition: the minimal one, with the keyword switch still in force.
    for switch, sidebands in (("on", ["keywords"]), ("off", [])):
        data = root / f"c9-minimal-{switch}"
        data.mkdir(parents=True)
        daemon = Daemon(data, extra_env={"ENGRAM_KEYWORD_INDEX": switch, "ENGRAM_COMPOSITION": ""})
        try:
            composition = Mcp(daemon.address).call("describe", {})["composition"]
        finally:
            daemon.stop()
        roles = [composition[role]["kind"] for role in ("log", "state", "content")]
        holds = holds and roles == ["file"] * 3
        holds = holds and [entry["name"] for entry in composition["sidebands"]] == sidebands
    said.append(
        "no composition: the file backend takes log, state and content; the keyword switch "
        "decides the side-band"
    )

    # A composition file that names SQLite: the database is what holds the log.
    data = root / "c9-sqlite"
    data.mkdir(parents=True)
    daemon = Daemon(data, extra_env=composition_env(data, "sqlite"))
    try:
        client = Mcp(daemon.address)
        client.call("text_write", {"path": "a.md", "body": "in the database"})
        composition = client.call("describe", {})["composition"]
    finally:
        daemon.stop()
    in_database = (data / "engram.db").is_file() and not (data / "tenant-a" / "log.jsonl").exists()
    holds = holds and composition["log"] == SQLITE and composition["state"] == SQLITE
    holds = holds and in_database
    said.append(
        "a composition naming SQLite: log and state are `main` (sqlite), kept in engram.db "
        f"{in_database}"
    )

    # Every invalid composition stops the process with the rule.
    stopped = 0
    for label, composition, named in INVALID:
        data = root / f"c9-invalid-{stopped}"
        data.mkdir(parents=True)
        file = root / f"c9-invalid-{stopped}.json"
        file.write_text(json.dumps(composition), encoding="utf-8")
        ran = engramd_once(data, {"ENGRAM_COMPOSITION": str(file)})
        refused = (
            ran.returncode != 0
            and "LISTENING" not in ran.stdout
            and "the composition is not valid" in ran.stderr
            and all(part in ran.stderr for part in named)
            and not list(data.iterdir())
        )
        if not refused:
            holds = False
            said.append(f"NOT refused: {label}: exit {ran.returncode}, {ran.stderr.strip()[:160]}")
        stopped += refused
    said.append(
        f"{stopped} of {len(INVALID)} invalid compositions stop the process, exit non-zero, "
        "naming the rule"
    )
    return holds, "; ".join(said)


def describe_is_what_serves(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    """What describe says against what the data root shows and what a call does."""
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        client.call("text_write", {"path": "a.md", "body": "kingfisher"})
        described = client.call("describe", {})
        found = client.call("search", {"query": "kingfisher"})
    finally:
        daemon.stop()
    composition = described["composition"]
    paths = {path["name"]: path for path in described["access_paths"]}
    log_kind = composition["log"]["kind"]
    where = {"file": root / "tenant-a" / "log.jsonl", "sqlite": root / "engram.db"}
    log_is_there = (
        where[log_kind].exists() and not where["sqlite" if log_kind == "file" else "file"].exists()
    )
    state = composition["state"]["name"]
    providers_hold = (
        all(
            paths[name].get("provider") == state
            for name in ("by_path", "history", "by_prefix", "literal_search", "lineage")
        )
        and paths["by_version"].get("provider") == composition["log"]["name"]
        and paths["media_range"].get("provider") == composition["content"]["name"]
        and paths["keyword_search"].get("provider") == composition["sidebands"][0]["name"]
        and "provider" not in paths["semantic_search"]
    )
    ready_reads = paths["keyword_search"]["status"] == "ready" and found.get("total") == 1

    off = root.parent / f"{root.name}-off"
    off.mkdir()
    daemon = Daemon(off, extra_env=index_off(off, composition_env(off, log_kind)))
    try:
        client = Mcp(daemon.address)
        client.call("text_write", {"path": "a.md", "body": "kingfisher"})
        keyword = {path["name"]: path for path in client.call("describe", {})["access_paths"]}[
            "keyword_search"
        ]
        is_error, refused = client.call_raw("search", {"query": "kingfisher"})
    finally:
        daemon.stop()
    unsupported_is_refused = (
        keyword["status"] == "unsupported"
        and "provider" not in keyword
        and is_error
        and refused.get("code") == "unsupported"
    )
    holds = (
        log_is_there
        and providers_hold
        and ready_reads
        and unsupported_is_refused
        and described["writer"] is True
        and described["limits"]["group_batches"] == 64
    )
    return holds, (
        f"log on `{composition['log']['name']}` ({log_kind}) and its file is there {log_is_there}; "
        f"each path names the backend that serves it {providers_hold}; keyword search said ready "
        f"and served {found.get('total')} hit; with the index off it says "
        f"{keyword['status']} and the search is refused as {refused.get('code')}; writer "
        f"{described['writer']}; group limit {described['limits']['group_batches']}"
    )


# --- C13: old data directories ------------------------------------------------


def old_directories_read_back(root: pathlib.Path) -> tuple[bool, str]:
    """Each old directory twice: started as it is, and imported into SQLite."""
    holds = True
    said = []
    for name in OLD_DIRECTORIES:
        fixture = FIXTURES / name
        recorded = json.loads((fixture / "digests.json").read_text())["log_sha256"]
        reads = json.loads((fixture / "reads.json").read_text())
        holds = holds and len(reads) >= 50
        for composition in COMPOSITIONS:
            data = root / f"c13-{name}-{composition}"
            shutil.copytree(fixture / "data", data)
            env = composition_env(data, composition)
            imported = ""
            if composition != "file":
                # Asked for by name: nothing is imported by starting.
                code, _, err = processes.engramd_once(data, env, "import")
                rows = sum(
                    len(processes.stored_positions(data, composition, tenant))
                    for tenant in sorted({grant["tenant"] for grant in TOKENS.values()})
                )
                lines = sum(
                    len((tenant / "log.jsonl").read_text().splitlines())
                    for tenant in data.iterdir()
                    if (tenant / "log.jsonl").exists()
                )
                holds = holds and code == 0 and rows == lines
                imported = f"import exit {code}, {rows} of {lines} records carried" + (
                    f" ({err.strip()})" if code != 0 else ""
                )
            daemon = Daemon(data, extra_env=env)
            try:
                differences = replay_recorded_reads(daemon.address, reads)
            finally:
                daemon.stop()
            unchanged = log_digests(data) == recorded
            holds = holds and not differences and unchanged
            said.append(
                f"{name} on {composition}: "
                + (f"{imported}; " if imported else "")
                + f"{len(reads) - len(differences)} of {len(reads)} recorded reads answer the "
                f"same, log files unchanged {unchanged}"
                + (f", first difference {differences[0]}" if differences else "")
            )
    return holds, "; ".join(said)


# --- C11: several processes on one data root ----------------------------------

NOT_WRITER = "not_servable/not_writer"


def several_processes(root: pathlib.Path) -> tuple[bool, str]:
    """The scenarios of `tests/e2e/processes.py`, on the daemon's own lease."""
    roots = {name: root / f"c11-{name}" for name in ("reads", "kill", "stop", "stall", "files")}
    for data in roots.values():
        data.mkdir()
    reads_only = processes.a_second_process_serves_reads_only(roots["reads"], None)
    second_reads = (
        reads_only["second_reads"].get("outcome") == "served"
        and reads_only["second_reads_later"]["item"]["body"] == "written again"
        and reads_only["second_is_writer"] is False
        and reads_only["second_write"] == NOT_WRITER
        and reads_only["second_write_after_a_lease"] == NOT_WRITER
        and reads_only["first_still_writer"] is True
        and reads_only["positions"] == [1, 2]
    )

    taken = processes.the_other_process_takes_over(roots["kill"], None)
    bound = taken["bound"]
    took_over = (
        taken["write_before_the_kill"] == NOT_WRITER
        and taken["seconds_until_writer"] is not None
        and taken["seconds_until_writer"] <= bound
        and taken["write_after"] == "applied"
        and taken["positions"] == [1, 2]
        and taken["keyword_search_refused"] is False
        and taken["keyword_hits"] == 1
    )

    stopped = processes.a_stopped_writer_is_refused_when_it_resumes(roots["stop"], None)
    resumed_refused = (
        stopped["seconds_until_writer"] is not None
        and stopped["write_meanwhile"] == "applied"
        and stopped["resumed_write"] == NOT_WRITER
        and stopped["resumed_write_again"] == NOT_WRITER
        and stopped["old_is_writer"] is False
        and stopped["new_is_writer"] is True
        and stopped["late_text_on_new"] == "not_found"
        and stopped["positions_after_resume"] == [1, 2]
        and stopped["next_write_position"] == 3
    )

    stalled = processes.a_commit_stalled_past_the_lease_does_not_land(roots["stall"], None)
    stalled_refused = (
        stalled["seconds_until_writer"] is not None
        and stalled["stalled_write"] == NOT_WRITER
        and stalled["positions_before_release"] == [1]
        and stalled["positions_after_release"] == [1]
        and stalled["stalled_text_on_new"] == "not_found"
        and stalled["next_write_position"] == 2
    )

    files = processes.a_second_process_on_files_does_not_serve(roots["files"])
    files_refuse = (
        files["second_exit"] not in (0, None)
        and files["second_listened"] is False
        and "tenant-a" in files["second_said"]
        and "another process" in files["second_said"]
        and files["first_goes_on"] == "applied"
    )

    def seconds(value: float | None) -> str:
        return "never" if value is None else f"{value:.1f} s"

    holds = second_reads and took_over and resumed_refused and stalled_refused and files_refuse
    return holds, (
        f"SQLite: the second process reads what the first writes, says writer "
        f"{reads_only['second_is_writer']}, and its writes are {reads_only['second_write']} at "
        f"once and {reads_only['second_write_after_a_lease']} after more than a lease; log "
        f"positions {reads_only['positions']}. Writer killed: the other says it is the writer "
        f"after {seconds(taken['seconds_until_writer'])} without being written to (bound "
        f"{bound:.0f} s), its write is {taken['write_after']} at position "
        f"{taken['position_after']}, keyword search serves {taken['keyword_hits']} hit. Writer "
        f"stopped by SIGSTOP for {stopped['seconds_stopped']:.1f} s: the other took over after "
        f"{seconds(stopped['seconds_until_writer'])} and wrote; resumed, its writes are "
        f"{stopped['resumed_write']} twice, log positions {stopped['positions_after_resume']}, "
        f"the next write is at {stopped['next_write_position']}. Commit held up before its "
        f"append until the other had the tenant: let go, it is {stalled['stalled_write']}, log "
        f"positions {stalled['positions_after_release']}. Files: a second process exits "
        f"{files['second_exit']} saying {files['second_said']!r}"
    )


# --- C12: an object sent in parts ---------------------------------------------

BIG_BYTES = 100 * 1024 * 1024
# What the process may hold more of, between requests, while it takes the
# object in: a few parts' worth, far from the object's size.
GROWTH_LIMIT_MB = 32.0


def big_object() -> bytes:
    """100 MiB that no two parts of share: each mebibyte begins with its number."""
    block = bytes(range(256)) * 4096
    return b"".join(
        index.to_bytes(8, "big") + block[8:] for index in range(BIG_BYTES // len(block))
    )


def charged_mb(pid: int) -> float:
    """The memory a process holds, without what it freed.

    On macOS `ps` goes on counting pages a process has freed until the
    system takes them back, so after a run of large short-lived buffers its
    resident size says hundreds of megabytes for a process holding a few.
    `vmmap` reports the physical footprint, which leaves those pages out.
    Elsewhere the resident size is the reading there is.
    """
    if sys.platform == "darwin":
        shown = subprocess.run(
            ["vmmap", "-summary", str(pid)], capture_output=True, text=True, check=False
        ).stdout
        for line in shown.splitlines():
            if line.startswith("Physical footprint:"):
                value = line.split(":", 1)[1].strip()
                return float(value[:-1]) * {"K": 1 / 1024, "M": 1.0, "G": 1024.0}[value[-1]]
    return resident_mb(pid)


def register_media(client: Mcp, path: str, digest: str, size: int) -> dict:
    return client.call(
        "media_write",
        {"path": path, "media_type": "application/octet-stream", "size": size, "digest": digest},
    )


def upload_in_parts(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    """Send 100 MiB in parts across a restart, then read it back by range."""
    data = big_object()
    digest = uploads.digest_of(data)
    half = None
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        limits = client.call("describe", {})["limits"]
        # A sender that asks before it sends 100 MiB is told no by name.
        whole_put, refusal = uploads.offer(daemon.address, "PUT", f"/content/{digest}", len(data))
        whole_code = uploads.error_of(refusal)["code"] if whole_put != 100 else "go on"
        half = uploads.send(daemon.address, data, stop_after=6)
        unread, _ = uploads.read_range(daemon.address, digest, 0, 0)
        early = register_media(client, "media/big.bin", digest, len(data))
        early_complete, body = uploads.complete(daemon.address, half["upload_id"])
        early_code = uploads.error_of(body)["code"]
        # Over the total bound: refused when it is begun, before a byte is sent.
        over_status, over = uploads.begin(daemon.address, digest, limits["media_bytes"] + 1)
        over_code = over.get("error", {}).get("code")
        # Two parts that arrive whole and do not hash to the digest declared.
        wrong = bytearray(data[: limits["part_bytes"] + 4096])
        claimed = uploads.digest_of(bytes(wrong))
        wrong[limits["part_bytes"] + 7] ^= 0xFF
        _, begun = uploads.begin(daemon.address, claimed, len(wrong))
        for part in range(begun["parts"]):
            piece = uploads.part_of(bytes(wrong), begun["part_bytes"], part)
            uploads.put_part(daemon.address, begun["upload_id"], part, piece)
        corrupt_status, body = uploads.complete(daemon.address, begun["upload_id"])
        corrupt_code = uploads.error_of(body)["code"]
        corrupt_read, _ = uploads.read_range(daemon.address, claimed, 0, 0)
        corrupt_left = (root / "tenant-a/content/uploads" / begun["upload_id"]).exists()
    finally:
        daemon.stop()

    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        baseline = charged_mb(daemon.process.pid)
        peak = baseline
        resumed_status, resumed = uploads.begin(daemon.address, digest, len(data))
        for part in range(resumed["parts"]):
            if part in resumed["received"]:
                continue
            piece = uploads.part_of(data, resumed["part_bytes"], part)
            uploads.put_part(daemon.address, resumed["upload_id"], part, piece)
            peak = max(peak, charged_mb(daemon.process.pid))
        started = time.perf_counter()
        completed, _ = uploads.complete(daemon.address, resumed["upload_id"])
        completing = time.perf_counter() - started
        peak = max(peak, charged_mb(daemon.process.pid))
        registered = register_media(client, "media/big.bin", digest, len(data))
        # Ranges inside a part, across the cut between two, and the last bytes.
        cut = resumed["part_bytes"]
        ranges = [(0, 65535), (cut - 4096, cut + 4095), (len(data) - 65536, len(data) - 1)]
        same = []
        range_seconds = []
        for start, end in ranges:
            started = time.perf_counter()
            status, body = uploads.read_range(daemon.address, digest, start, end)
            range_seconds.append(time.perf_counter() - started)
            same.append(status == 206 and body == data[start : end + 1])
        stat = client.call("media_stat", {"path": "media/big.bin"})
        # The whole object, in the largest ranges one read gives, hashes to
        # the digest. Every range read checks the whole object first, so the
        # fewer the reads the sooner this is done.
        hasher = hashlib.sha256()
        step = limits["range_bytes"]
        for start in range(0, len(data), step):
            end = min(start + step, len(data)) - 1
            _, body = uploads.read_range(daemon.address, digest, start, end)
            hasher.update(body)
        read_back = "sha256:" + hasher.hexdigest()
    finally:
        daemon.stop()
    left = root / "tenant-a" / "content" / "uploads"
    # A finished upload keeps its sealed note for the sweep of the later
    # run; what it must not leave is a part.
    leftovers = (
        sorted(
            str(path.relative_to(left))
            for path in left.rglob("*")
            if path.is_file() and path.name != "note"
        )
        if left.exists()
        else []
    )
    growth = peak - baseline
    holds = (
        (whole_put, whole_code) == (413, "media_too_large")
        and limits["media_put_bytes"] < len(data) <= limits["media_bytes"]
        and half["sent"] == [0, 1, 2, 3, 4, 5]
        and unread == 404
        and early.get("outcome") == "rejected"
        and early["violations"][0]["code"] == "content_missing"
        and (early_complete, early_code) == (409, "upload_incomplete")
        and (over_status, over_code) == (413, "media_too_large")
        and (corrupt_status, corrupt_code) == (400, "content_corrupt")
        and corrupt_read == 404
        and not corrupt_left
        and resumed_status == 200
        and resumed["upload_id"] == half["upload_id"]
        and resumed["received"] == [0, 1, 2, 3, 4, 5]
        and completed == 204
        and registered.get("outcome") == "applied"
        and all(same)
        and read_back == digest
        and stat["item"]["size"] == len(data)
        and not leftovers
        and growth <= GROWTH_LIMIT_MB
    )
    return holds, (
        f"{len(data) >> 20} MiB in {resumed.get('parts')} parts of "
        f"{resumed.get('part_bytes', 0) >> 20} MiB; one whole PUT of it is refused with "
        f"{whole_put} {whole_code} before any of it is sent; 6 parts sent, then before "
        f"completing: a read is {unread}, media_write is "
        f"{early.get('outcome')} ({early['violations'][0]['code']}), completing is "
        f"{early_complete} {early_code}; after a restart the same upload "
        f"{resumed.get('upload_id') == half['upload_id']} lists parts "
        f"{resumed.get('received')}; the rest sent, completing took {completing:.1f} s and "
        f"answered {completed}; media_write {registered.get('outcome')}; "
        f"{sum(same)} of {len(ranges)} ranges read back the same ({min(range_seconds):.1f} s "
        f"each: a range read checks the whole object first) and the whole object read back "
        f"hashes to its digest {read_back == digest}; no parts left {not leftovers}; the "
        f"process held {growth:.0f} MB more at most, between parts, while taking it in (limit "
        f"{GROWTH_LIMIT_MB:.0f}); an object declared one byte over the {limits['media_bytes']} "
        f"byte bound is refused at the start with {over_status} {over_code}; two parts that do "
        f"not hash to the digest declared: completing is {corrupt_status} {corrupt_code}, a "
        f"read is {corrupt_read}, parts left {corrupt_left}"
    )


# --- C14: the texts kept as files ---------------------------------------------


def copy_of(root: pathlib.Path) -> dict[str, str]:
    """Every file of tenant-a's copy of the texts, by path, with its text."""
    base = root / "tenant-a" / "files"
    if not base.exists():
        return {}
    return {
        str(file.relative_to(base)): file.read_text(encoding="utf-8")
        for file in sorted(base.rglob("*"))
        if file.is_file()
    }


def texts_as_files(root: pathlib.Path) -> tuple[bool, str]:
    """Write, look in the directory, throw the copy away, edit it by hand."""
    root.mkdir()
    env = {"ENGRAM_KEYWORD_INDEX": "off"}
    texts = {
        "notes/plan.md": "Repaint the east wall before winter.\n",
        "笔记/会议.md": "上线推迟到周四。\n",
        "archive/2026/old.md": "kept for the record",
    }
    daemon = Daemon(root, extra_env=env)
    try:
        client = Mcp(daemon.address)
        for path, body in texts.items():
            client.call("text_write", {"path": path, "body": body})
        client.call("text_write", {"path": "../outside.md", "body": "has no place"})
        written = copy_of(root)
        skipped_file = root / "tenant-a" / "files.skipped.json"
        skipped = json.loads(skipped_file.read_text()) if skipped_file.exists() else []
        unsafe_read = client.call("text_read", {"path": "../outside.md"})
    finally:
        daemon.stop()
    escaped = (root / "tenant-a" / "outside.md").exists() or (root / "outside.md").exists()

    shutil.rmtree(root / "tenant-a" / "files")
    shutil.rmtree(root / "tenant-a" / "files.meta")
    rebuilt_code, rebuilt_out, _ = processes.engramd_once(root, env, "rebuild-files")
    rebuilt = copy_of(root)
    clean_code, _, _ = processes.engramd_once(root, env, "check-files")

    edited = root / "tenant-a" / "files" / "notes" / "plan.md"
    edited.write_text("edited by hand")
    daemon = Daemon(root, extra_env=env)
    try:
        read = Mcp(daemon.address).call("text_read", {"path": "notes/plan.md"})
    finally:
        daemon.stop()
    drift_code, drift_out, drift_err = processes.engramd_once(root, env, "check-files")
    still_edited = edited.read_text() == "edited by hand"
    processes.engramd_once(root, env, "rebuild-files")
    restored = copy_of(root)

    holds = (
        written == texts
        and [(entry["path"], entry["reason"]) for entry in skipped]
        == [("../outside.md", "parent_component")]
        and unsafe_read.get("outcome") == "served"
        and not escaped
        and rebuilt_code == 0
        and rebuilt == texts
        and clean_code == 0
        and read["item"]["body"] == texts["notes/plan.md"]
        and drift_code not in (0, None)
        and "changed notes/plan.md" in drift_out
        and still_edited
        and restored == texts
    )
    return holds, (
        f"{len(written)} texts written, {len(written)} files at the same paths with the same "
        f"text {written == texts}; `../outside.md` is not written anywhere {not escaped}, is "
        f"listed as {[entry['reason'] for entry in skipped]} and still reads "
        f"{unsafe_read.get('outcome')}; copy removed, rebuild-files exits {rebuilt_code} "
        f"({rebuilt_out.splitlines()[0] if rebuilt_out else ''}) and the files are the same "
        f"{rebuilt == texts}, check-files exits {clean_code}; a file edited by hand: the read "
        f"answers the committed text {read['item']['body'] == texts['notes/plan.md']}, "
        f"check-files exits {drift_code} saying {drift_err.strip()!r} and leaves the file "
        f"{still_edited}, rebuild-files puts the text back {restored == texts}"
    )


# --- C15: the readings on record -----------------------------------------------

RESTART_STORED = 2500


def restart_cost(root: pathlib.Path, env: dict[str, str]) -> tuple[bool, str]:
    """What a restart costs once 2,500 texts are stored, and that it serves them."""
    quiet = index_off(root, env)
    daemon = Daemon(root, extra_env=quiet)
    try:
        client = Mcp(daemon.address)
        for index in range(RESTART_STORED):
            client.call("text_write", {"path": f"notes/{index:05d}.md", "body": f"note {index}"})
    finally:
        daemon.stop()
    times = []
    served = True
    for _ in range(3):
        started = time.perf_counter()
        daemon = Daemon(root, extra_env=quiet)
        try:
            last = Mcp(daemon.address).call(
                "text_read", {"path": f"notes/{RESTART_STORED - 1:05d}.md"}
            )
            times.append(time.perf_counter() - started)
            served = served and last.get("outcome") == "served"
            served = served and last["position"] == RESTART_STORED
        finally:
            daemon.stop()
    return served, (
        f"keyword index off; {RESTART_STORED} texts stored; from starting the process to its "
        f"first answer: {min(times):.2f} s (three restarts: "
        + ", ".join(f"{one:.2f}" for one in times)
        + f"); the last write is served at position {RESTART_STORED} {served}. The start "
        "commit took 0.58 s on the file backend. The structural readings come from `python3 "
        "scripts/quality_read.py` and the mutation runs from `cargo mutants`; neither is run "
        "here"
    )


# Criteria of this run that the script does not implement yet. None are left.
PENDING: dict[str, str] = {}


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
        if wanted("C4"):
            criterion("C4", conformance)
        if wanted("C5"):
            criterion("C5", lambda: same_answers_on_both(root))
        if wanted("C6"):
            per_composition("C6", root, killed_after_append)
        if wanted("C7"):
            criterion("C7", lambda: writes_at_once(root / "c7"))
        if wanted("C8"):
            criterion("C8", hang_ups)
        if wanted("C9"):
            criterion("C9", lambda: compositions_take_effect_or_stop(root))
        if wanted("C10"):
            per_composition("C10", root, describe_is_what_serves)
        if wanted("C11"):
            criterion("C11", lambda: several_processes(root))
        if wanted("C12"):
            per_composition("C12", root, upload_in_parts)
        if wanted("C13"):
            criterion("C13", lambda: old_directories_read_back(root))
        if wanted("C14"):
            criterion("C14", lambda: texts_as_files(root / "c14"))
        if wanted("C15"):
            per_composition("C15", root, restart_cost)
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
