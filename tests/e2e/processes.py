"""Scenarios with more than one real daemon on one data root.

Each scenario starts real processes on real files, drives them over HTTP,
and returns what it saw as plain facts. The end-to-end tests assert on the
facts; the acceptance script prints them. Nothing here decides a verdict.

The SQLite composition is the one several processes can share: its log and
state are one database file. `lease_seconds` shortens the writer's lease so
a suite does not wait ten seconds per takeover; `None` leaves the daemon's
own default, which is what the acceptance script measures.
"""

from __future__ import annotations

import contextlib
import http.client
import json
import os
import pathlib
import signal
import sqlite3
import subprocess
import threading
import time
from typing import Any

from support import BINARY, TOKENS, Daemon, Mcp, composition_env

DEFAULT_LEASE_SECONDS = 10.0
# The renewal interval is three tenths of the lease.
RENEWAL_SHARE = 0.3
# What a loaded machine may add on top of the lease and one renewal interval.
SLACK_SECONDS = 2.0


def takeover_bound(lease_seconds: int | None) -> float:
    """How long after its writer is gone a tenant may stay without one."""
    lease = DEFAULT_LEASE_SECONDS if lease_seconds is None else float(lease_seconds)
    return lease + lease * RENEWAL_SHARE + SLACK_SECONDS


def shared_env(root: pathlib.Path, lease_seconds: int | None) -> dict[str, str]:
    env = composition_env(root, "sqlite")
    if lease_seconds is not None:
        env["ENGRAM_LEASE_SECONDS"] = str(lease_seconds)
    return env


def stored_positions(root: pathlib.Path, composition: str, tenant: str = "tenant-a") -> list[int]:
    """The positions in a tenant's log, read from where the composition keeps it."""
    if composition == "file":
        log = root / tenant / "log.jsonl"
        return [json.loads(line)["position"] for line in log.read_text().splitlines()]
    # Opened read-write though it only reads: a database in WAL mode cannot
    # be opened read-only once its last user has gone and taken the shared
    # memory file along.
    database = sqlite3.connect(f"file:{root / 'engram.db'}?mode=rw", uri=True, timeout=5)
    try:
        rows = database.execute(
            "SELECT position FROM log WHERE tenant = ? ORDER BY position", (tenant,)
        ).fetchall()
    finally:
        database.close()
    return [row[0] for row in rows]


def is_writer(client: Mcp) -> bool:
    return bool(client.call("describe", {})["writer"])


def wait_until_writer(client: Mcp, bound: float) -> float | None:
    """Seconds until `describe` says this process is the writer; None past `bound`."""
    started = time.monotonic()
    while time.monotonic() - started < bound:
        if is_writer(client):
            return time.monotonic() - started
        time.sleep(0.1)
    return None


def refusal(result: dict) -> str:
    """`outcome` of a write, with the code when it was not served."""
    if result.get("outcome") == "not_servable":
        return f"not_servable/{result.get('code')}"
    return str(result.get("outcome"))


def write(client: Mcp, path: str, body: str) -> dict:
    return client.call("text_write", {"path": path, "body": body})


def keyword(client: Mcp, word: str) -> str:
    """What a keyword search for `word` comes to: hits and readiness, or the refusal."""
    refused, reply = client.call_raw("search", {"query": word, "mode": "keyword"})
    if refused:
        return f"refused/{reply.get('code')}"
    return f"{len(reply.get('hits', []))} hit(s), {reply.get('coverage', {}).get('readiness')}"


def keyword_status(client: Mcp) -> str:
    paths = client.call("describe", {})["access_paths"]
    return next(path["status"] for path in paths if path["name"] == "keyword_search")


def a_second_process_serves_reads_only(root: pathlib.Path, lease_seconds: int | None) -> dict:
    """Two processes on one SQLite composition: one writes, both read."""
    env = shared_env(root, lease_seconds)
    first = Daemon(root, extra_env=env)
    try:
        writer = Mcp(first.address)
        one = write(writer, "notes/a.md", "written by the first process")
        second = Daemon(root, extra_env=env)
        try:
            reader = Mcp(second.address)
            facts: dict[str, Any] = {
                "first_is_writer": is_writer(writer),
                "second_is_writer": is_writer(reader),
                "second_reads": reader.call("text_read", {"path": "notes/a.md"}),
                "second_lists": [
                    item["path"] for item in reader.call("item_list", {"prefix": ""})["items"]
                ],
                "second_write": refusal(write(reader, "notes/b.md", "from the second")),
            }
            # The second process sees what the first writes after it started.
            two = writer.call(
                "text_write",
                {
                    "path": "notes/a.md",
                    "body": "written again",
                    "based_on": one["receipt"]["version"],
                },
            )
            facts["later_write"] = refusal(two)
            facts["second_reads_later"] = reader.call("text_read", {"path": "notes/a.md"})
            # The keyword index is the writer's to advance and anyone's to read.
            facts["second_keyword_status"] = keyword_status(reader)
            facts["second_keyword"] = keyword(reader, "again")
            facts["first_keyword"] = keyword(writer, "again")
            # The first stays the writer over several renewal intervals.
            time.sleep(takeover_bound(lease_seconds) - SLACK_SECONDS + 1.0)
            facts["second_write_after_a_lease"] = refusal(
                write(reader, "notes/c.md", "from the second, later")
            )
            facts["first_still_writer"] = is_writer(writer)
            facts["positions"] = stored_positions(root, "sqlite")
            return facts
        finally:
            second.stop()
    finally:
        first.stop()


def the_other_process_takes_over(root: pathlib.Path, lease_seconds: int | None) -> dict:
    """Kill the writer; the other process starts accepting writes by itself."""
    env = shared_env(root, lease_seconds)
    bound = takeover_bound(lease_seconds)
    first = Daemon(root, extra_env=env)
    second = None
    try:
        write(Mcp(first.address), "notes/a.md", "alpha from the first writer")
        second = Daemon(root, extra_env=env)
        survivor = Mcp(second.address)
        before = refusal(write(survivor, "notes/early.md", "too early"))
        first.process.kill()
        first.process.wait()
        killed = time.monotonic()
        # Nobody writes: the survivor has to notice on its own.
        unasked = wait_until_writer(survivor, bound + 5.0)
        after = write(survivor, "notes/b.md", "beta from the second writer")
        took = time.monotonic() - killed
        search = survivor.call_raw("search", {"query": "alpha", "mode": "keyword"})
        return {
            "bound": bound,
            "write_before_the_kill": before,
            "seconds_until_writer": unasked,
            "write_after": refusal(after),
            "seconds_until_write": took,
            "position_after": after.get("receipt", {}).get("position"),
            "reads_the_first_writers": survivor.call("text_read", {"path": "notes/a.md"}).get(
                "outcome"
            ),
            "keyword_search_refused": search[0],
            "keyword_hits": len(search[1].get("hits", [])),
            "positions": stored_positions(root, "sqlite"),
        }
    finally:
        if second is not None:
            second.stop()
        first.stop()


def a_stopped_writer_is_refused_when_it_resumes(
    root: pathlib.Path, lease_seconds: int | None
) -> dict:
    """Stop the writer with a real signal for longer than its lease, then let it go on."""
    env = shared_env(root, lease_seconds)
    bound = takeover_bound(lease_seconds)
    first = Daemon(root, extra_env=env)
    second = None
    try:
        old = Mcp(first.address)
        write(old, "notes/a.md", "before the pause")
        second = Daemon(root, extra_env=env)
        new = Mcp(second.address)
        os.kill(first.process.pid, signal.SIGSTOP)
        stopped = time.monotonic()
        try:
            unasked = wait_until_writer(new, bound + 5.0)
            meanwhile = write(new, "notes/b.md", "written while the old writer was stopped")
        finally:
            os.kill(first.process.pid, signal.SIGCONT)
        paused = time.monotonic() - stopped
        resumed = write(old, "notes/late.md", "from the writer that was stopped")
        meanwhile_warnings = [w["code"] for w in meanwhile.get("receipt", {}).get("warnings", [])]
        positions = stored_positions(root, "sqlite")
        again = write(old, "notes/late.md", "once more")
        next_write = write(new, "notes/c.md", "the new writer goes on")
        return {
            "bound": bound,
            "seconds_until_writer": unasked,
            "seconds_stopped": paused,
            "write_meanwhile": refusal(meanwhile),
            "write_meanwhile_warnings": meanwhile_warnings,
            "keyword_on_new": keyword(new, "stopped"),
            "keyword_on_old": keyword(old, "stopped"),
            "resumed_write": refusal(resumed),
            "resumed_write_again": refusal(again),
            "old_is_writer": is_writer(old),
            "new_is_writer": is_writer(new),
            "late_text_on_new": new.call("text_read", {"path": "notes/late.md"}).get("outcome"),
            "positions_after_resume": positions,
            "next_write_position": next_write.get("receipt", {}).get("position"),
        }
    finally:
        with contextlib.suppress(ProcessLookupError):
            os.kill(first.process.pid, signal.SIGCONT)
        if second is not None:
            second.stop()
        first.stop()


def a_commit_stalled_past_the_lease_does_not_land(
    root: pathlib.Path, lease_seconds: int | None
) -> dict:
    """Hold the writer up in the middle of a commit until another process has the tenant.

    The debug build stops between deciding a batch and appending its record
    for as long as a flag file exists. The other process takes the tenant
    over and writes nothing, so the log head is still where the stalled
    commit expects it: only the lease check inside the append stands between
    the stalled record and the log.
    """
    env = shared_env(root, lease_seconds)
    bound = takeover_bound(lease_seconds)
    flag = root.parent / f"{root.name}.pause"
    first = Daemon(
        root,
        extra_env={**env, "ENGRAM_PAUSE_AT": "before_append", "ENGRAM_PAUSE_WHILE": str(flag)},
    )
    second = None
    try:
        old = Mcp(first.address)
        write(old, "notes/a.md", "before the stall")
        second = Daemon(root, extra_env=env)
        new = Mcp(second.address)
        flag.write_text("hold")
        stalled: dict[str, Any] = {}

        def stalled_write() -> None:
            client = Mcp(first.address)
            # The answer comes only after the stall, which outlasts a lease.
            client.timeout = bound + 30.0
            with contextlib.suppress(OSError, http.client.HTTPException):
                stalled["result"] = write(client, "notes/stalled.md", "decided before the stall")

        thread = threading.Thread(target=stalled_write)
        thread.start()
        unasked = wait_until_writer(new, bound + 5.0)
        before_release = stored_positions(root, "sqlite")
        flag.unlink()
        thread.join(timeout=bound + 30.0)
        after_release = stored_positions(root, "sqlite")
        next_write = write(new, "notes/b.md", "the new writer's first")
        return {
            "bound": bound,
            "seconds_until_writer": unasked,
            "stalled_write": refusal(stalled.get("result", {"outcome": "no answer"})),
            "positions_before_release": before_release,
            "positions_after_release": after_release,
            "stalled_text_on_new": new.call("text_read", {"path": "notes/stalled.md"}).get(
                "outcome"
            ),
            "next_write": refusal(next_write),
            "next_write_position": next_write.get("receipt", {}).get("position"),
        }
    finally:
        with contextlib.suppress(FileNotFoundError):
            flag.unlink()
        if second is not None:
            second.stop()
        first.stop()


def engramd_once(
    root: pathlib.Path, env: dict[str, str], *arguments: str
) -> tuple[int | None, str, str]:
    """Run the daemon binary to its end: a subcommand, or a start that is refused.

    Returns the exit code, standard output and standard error. A process
    that is still running after ten seconds, because it started serving, is
    killed, and its exit code is `None`.
    """
    full = {
        **os.environ,
        "ENGRAM_DATA_ROOT": str(root),
        "ENGRAM_BIND": "127.0.0.1:0",
        "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        **env,
    }
    process = subprocess.Popen(
        [str(BINARY), *arguments],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=full,
    )
    try:
        out, err = process.communicate(timeout=10)
        return process.returncode, out, err
    except subprocess.TimeoutExpired:
        process.kill()
        out, err = process.communicate()
        return None, out, err


# The minimal composition, written out: what a daemon runs on when it is
# given none, whatever composition the rest of a suite's run is on.
FILE_COMPOSITION = {
    "backends": [{"name": "files", "kind": "file"}, {"name": "keywords", "kind": "tantivy"}],
    "roles": {
        "log": ["files"],
        "state": ["files"],
        "content": ["files"],
        "sideband": ["keywords"],
        "keys": ["files"],
    },
}


def a_second_process_on_files_does_not_serve(root: pathlib.Path) -> dict:
    """The file composition is one process's: a second start says so and exits."""
    file = root.parent / f"{root.name}.files.json"
    file.write_text(json.dumps(FILE_COMPOSITION), encoding="utf-8")
    env = {"ENGRAM_COMPOSITION": str(file)}
    first = Daemon(root, extra_env=env)
    try:
        writer = Mcp(first.address)
        write(writer, "notes/a.md", "the only process")
        code, out, err = engramd_once(root, env)
        still = write(writer, "notes/b.md", "still the only process")
        return {
            "second_exit": code,
            "second_listened": "LISTENING" in out,
            "second_said": err.strip(),
            "first_goes_on": refusal(still),
        }
    finally:
        first.stop()
