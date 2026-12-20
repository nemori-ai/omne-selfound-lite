"""End-to-end: a reclaim makes the log shorter and keeps what is promised.

C16 and C17 on a real daemon over real files, on the composition under
test. A history is written under four kinds of promise (only the latest; a
period of days; for good; a legal hold), with an erased item and a write
asked under an operation id. `engramd reclaim` then runs with the service
stopped: the log holds fewer bytes, a removed version answers
`history_expired` with the earliest readable position, every current value
and every kept version reads as it did, an old feed cursor answers by
name, the operation id still replays, and a second run has nothing to do.

The reclaim is also stopped at each point between its steps. Stopped
before its baseline is installed, a restart serves the log as it was;
stopped after, the tenant is under maintenance until the reclaim is run
again, and then reads as a finished one does.
"""

from __future__ import annotations

import os
import pathlib
import sqlite3
import subprocess
import time

import pytest
from support import BINARY, COMPOSITION, Mcp, build_binary, composition_env
from test_identity_line import HomeDaemon

TENANT = "default"
# The lease a reclaim and a daemon take here: a reclaim stopped in the
# middle leaves its lease behind, and a daemon starts writing once it ends.
LEASE_SECONDS = "1"
# What a debug build exits with at a point it was told to stop at.
STOPPED = 86

RULES = [
    {"layer": "prefix", "target": "latest/", "history": "latest"},
    {"layer": "prefix", "target": "period/", "retention": {"kind": "period", "days": 30}},
    {"layer": "prefix", "target": "hold/", "retention": {"kind": "legal_hold", "basis": "case-7"}},
    {"layer": "prefix", "target": "erase/", "retention": {"kind": "on_request"}},
]


class ReclaimDaemon(HomeDaemon):
    """A daemon started from a home directory on the composition under test."""

    def __init__(self, home: pathlib.Path, extra: dict[str, str] | None = None):
        build_binary()
        home.mkdir(parents=True, exist_ok=True)
        self.env = {
            "PATH": os.environ["PATH"],
            "ENGRAM_HOME": str(home),
            "ENGRAM_BIND": "127.0.0.1:0",
            "ENGRAM_LEASE_SECONDS": LEASE_SECONDS,
            **composition_env(home / "data", COMPOSITION),
            **(extra or {}),
        }
        self.process = subprocess.Popen(
            [str(BINARY)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=self.env
        )
        stdout = self.process.stdout
        assert stdout is not None
        line = stdout.readline().strip()
        assert line.startswith("LISTENING "), line
        self.address = line.split(" ", 1)[1]


def started(home: pathlib.Path) -> tuple[ReclaimDaemon, Mcp]:
    daemon = ReclaimDaemon(home)
    return daemon, Mcp(daemon.address, daemon.run("token").stdout.strip())


def reclaim(
    home: pathlib.Path,
    crash_at: str | None = None,
    extra: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    env = {
        "PATH": os.environ["PATH"],
        "ENGRAM_HOME": str(home),
        "ENGRAM_LEASE_SECONDS": LEASE_SECONDS,
        **composition_env(home / "data", COMPOSITION),
        **(extra or {}),
    }
    if crash_at is not None:
        env["ENGRAM_CRASH_AT"] = crash_at
    return subprocess.run(
        [str(BINARY), "reclaim"], capture_output=True, text=True, env=env, timeout=120, check=False
    )


def log_bytes(home: pathlib.Path) -> int:
    """The bytes the tenant's log keeps: its records and its baseline."""
    data = home / "data"
    if COMPOSITION == "file":
        return sum(
            (data / TENANT / name).stat().st_size
            for name in ("log.jsonl", "log.baseline")
            if (data / TENANT / name).exists()
        )
    connection = sqlite3.connect(f"file:{data / 'engram.db'}?mode=rw", uri=True, timeout=5)
    try:
        held = connection.execute(
            "SELECT (SELECT COALESCE(sum(length(bytes)), 0) FROM log WHERE tenant = ?)"
            " + (SELECT COALESCE(sum(length(bytes)), 0) FROM baseline_record WHERE tenant = ?)",
            (TENANT, TENANT),
        ).fetchone()
    finally:
        connection.close()
    return int(held[0])


def positions(home: pathlib.Path) -> list[int]:
    """The positions of the records the tenant's log keeps outside its
    baseline, in order."""
    import json

    data = home / "data"
    if COMPOSITION == "file":
        log = data / TENANT / "log.jsonl"
        if not log.exists():
            return []
        return [json.loads(line)["position"] for line in log.read_text().splitlines()]
    connection = sqlite3.connect(f"file:{data / 'engram.db'}?mode=rw", uri=True, timeout=5)
    try:
        rows = connection.execute(
            "SELECT position FROM log WHERE tenant = ? ORDER BY position", (TENANT,)
        ).fetchall()
    finally:
        connection.close()
    return [row[0] for row in rows]


def has_baseline(home: pathlib.Path) -> bool:
    data = home / "data"
    if COMPOSITION == "file":
        return (data / TENANT / "log.baseline").exists()
    connection = sqlite3.connect(f"file:{data / 'engram.db'}?mode=rw", uri=True, timeout=5)
    try:
        return (
            connection.execute(
                "SELECT count(*) FROM baseline WHERE tenant = ?", (TENANT,)
            ).fetchone()[0]
            > 0
        )
    finally:
        connection.close()


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def declare(client: Mcp) -> None:
    proposed = client.call("model_change", {"policy": {"rules": RULES}})
    assert proposed["outcome"] == "proposed", proposed
    client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})


def code_of(client: Mcp, tool: str, arguments: dict) -> tuple[str, str]:
    is_error, payload = client.call_raw(tool, arguments)
    assert is_error, f"{tool} was served: {payload}"
    return payload["code"], payload["message"]


def body(client: Mcp, item_id: str, version: int | None = None) -> str:
    arguments: dict = {"item_id": item_id}
    if version is not None:
        arguments["version"] = version
    return client.call("text_read", arguments)["item"]["body"]


# A body long enough that what a reclaim removes outweighs what it adds:
# the reclaim record and the marks on the versions it keeps as stubs.
LONG = "a long paragraph of an early draft. " * 60


def written(client: Mcp) -> dict[str, str]:
    """A history under each promise; the items by name."""
    declare(client)
    for draft in range(1, 4):
        applied(client.call("text_write", {"path": "latest/draft.md", "body": f"{draft} {LONG}"}))
    latest = applied(client.call("text_write", {"path": "latest/a.md", "body": "a one"}))
    applied(client.call("text_append", {"path": "latest/a.md", "addition": " two"}))
    applied(client.call("text_append", {"path": "latest/a.md", "addition": " three"}))
    period = applied(client.call("text_write", {"path": "period/p.md", "body": "p one"}))
    applied(client.call("text_write", {"path": "period/p.md", "body": "p two"}))
    hold = applied(client.call("text_write", {"path": "hold/h.md", "body": "h one"}))
    applied(client.call("text_write", {"path": "hold/h.md", "body": "h two"}))
    kept = applied(client.call("text_write", {"path": "kept/k.md", "body": "k one"}))
    applied(client.call("text_write", {"path": "kept/k.md", "body": "k two"}))
    asked = {"path": "latest/r.md", "body": "r one", "operation_id": "op-r1"}
    replayed = applied(client.call("text_write", asked))
    applied(client.call("text_write", {"path": "latest/r.md", "body": "r two"}))
    erased = applied(client.call("text_write", {"path": "erase/e.md", "body": "e one"}))
    applied(client.call("item_erase", {"path": "erase/e.md"}))
    return {
        "latest": latest["item_id"],
        "period": period["item_id"],
        "hold": hold["item_id"],
        "kept": kept["item_id"],
        "replayed": replayed["item_id"],
        "erased": erased["item_id"],
    }


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def test_a_reclaim_shortens_the_log_and_keeps_what_is_promised(home):
    """C16: the log holds fewer bytes; removed versions answer by name; what
    is promised reads as before; the operation id replays; a second run has
    nothing to do."""
    daemon, client = started(home)
    try:
        items = written(client)
        before = {
            "a": body(client, items["latest"]),
            "a2": body(client, items["latest"], 2),
            "p1": body(client, items["period"], 1),
            "h1": body(client, items["hold"], 1),
            "k1": body(client, items["kept"], 1),
        }
        head = client.call("changes", {})["head"]
        assert client.call("describe", {})["earliest"] == 1
    finally:
        daemon.stop()
    bytes_before = log_bytes(home)

    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    assert f"reclaimed through position {head}: 5 versions removed" in ran.stdout, ran.stdout
    assert log_bytes(home) < bytes_before, (log_bytes(home), bytes_before)

    daemon, client = started(home)
    try:
        assert client.call("describe", {})["earliest"] == head + 1
        assert body(client, items["latest"]) == before["a"] == "a one two three"
        for version in (1, 2):
            code, message = code_of(
                client, "text_read", {"item_id": items["latest"], "version": version}
            )
            assert code == "history_expired", message
            assert f"earliest readable position is {head + 1}" in message, message
        # Replaced less than 30 days ago, held, and kept for good: as before.
        assert body(client, items["period"], 1) == before["p1"]
        assert body(client, items["hold"], 1) == before["h1"]
        assert body(client, items["kept"], 1) == before["k1"]
        code, _ = code_of(client, "text_read", {"item_id": items["erased"]})
        assert code == "erased"
        code, message = code_of(client, "changes", {})
        assert code == "history_expired", message
        assert client.call("changes", {"since": head})["outcome"] == "served"
        again = client.call(
            "text_write", {"path": "latest/r.md", "body": "r one", "operation_id": "op-r1"}
        )
        assert again["outcome"] == "replayed", again
        assert body(client, items["replayed"]) == "r two"
        applied(client.call("text_write", {"path": "latest/a.md", "body": "a four"}))
    finally:
        daemon.stop()

    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    assert "reclaimed through position" in ran.stdout, ran.stdout
    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    assert "nothing to reclaim" in ran.stdout, ran.stdout


def test_a_reclaim_is_refused_while_the_service_runs(home):
    """C17: the command takes the tenant's lease; a serving process holds it."""
    daemon, client = started(home)
    try:
        declare(client)
        applied(client.call("text_write", {"path": "latest/a.md", "body": "one"}))
        ran = reclaim(home)
        assert ran.returncode != 0, ran.stdout
        assert "stop it before reclaiming" in ran.stderr, ran.stderr
    finally:
        daemon.stop()


POINTS = [
    "reclaim_before_baseline",
    "reclaim_after_baseline",
    "reclaim_after_state",
    "reclaim_mid_prefix",
    "reclaim_before_sweep",
]


@pytest.mark.parametrize("point", POINTS)
def test_a_reclaim_stopped_between_steps_is_left_or_finished(home, point):
    """C17: stopped before the commit, the log is as it was and served;
    after it, the tenant is under maintenance until a second run finishes."""
    daemon, client = started(home)
    try:
        declare(client)
        first = applied(client.call("text_write", {"path": "latest/a.md", "body": "a one"}))
        for number in range(2, 6):
            applied(client.call("text_write", {"path": "latest/a.md", "body": f"a {number}"}))
        item = first["item_id"]
    finally:
        daemon.stop()
    bytes_before = log_bytes(home)
    head = positions(home)[-1]

    ran = reclaim(home, crash_at=point)
    assert ran.returncode == STOPPED, (point, ran.returncode, ran.stderr)
    # The prefix goes in two deletions: stopped between them, the log keeps
    # the records after the first half; before the sweep, none of them.
    if point == "reclaim_mid_prefix":
        assert positions(home)[0] == head // 2 + 1, positions(home)
    if point == "reclaim_before_sweep":
        assert positions(home) == [], positions(home)
    time.sleep(float(LEASE_SECONDS) + 0.5)

    daemon, client = started(home)
    try:
        if point == "reclaim_before_baseline":
            assert not has_baseline(home), "no baseline is left behind"
            assert log_bytes(home) == bytes_before, "the log is as it was"
            assert body(client, item, 1) == "a one"
            applied(client.call("text_write", {"path": "latest/a.md", "body": "a 6"}))
        else:
            code, message = code_of(client, "text_read", {"item_id": item})
            assert code == "maintenance", message
            assert "engramd reclaim" in message, message
    finally:
        daemon.stop()

    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    if point == "reclaim_before_baseline":
        assert "reclaimed through position" in ran.stdout, ran.stdout
    else:
        assert "finished the reclaim" in ran.stdout, ran.stdout

    daemon, client = started(home)
    try:
        code, message = code_of(client, "text_read", {"item_id": item, "version": 1})
        assert code == "history_expired", message
        latest = "a 6" if point == "reclaim_before_baseline" else "a 5"
        assert body(client, item) == latest
        applied(client.call("text_write", {"path": "latest/a.md", "body": "a 7"}))
    finally:
        daemon.stop()


# --- C18: a log written in an older format ------------------------------------


def old_strings(log: pathlib.Path) -> set[str]:
    """What the records of an older format keep in the clear: each text body
    and each path, long enough not to be a member name."""
    import json

    found: set[str] = set()
    for line in log.read_text(encoding="utf-8").splitlines():
        held = json.loads(line)
        record = held.get("record", held)
        for effect in record.get("effects", []):
            if effect.get("path"):
                found.add(effect["path"])
            body = (effect.get("value") or {}).get("body")
            if body and len(body) >= 8:
                found.add(body)
    return found


def data_env(data: pathlib.Path) -> dict[str, str]:
    """The environment `engramd reclaim` runs in over a fixture's data root."""
    import json

    from support import TOKENS

    return {
        "PATH": os.environ["PATH"],
        "ENGRAM_DATA_ROOT": str(data),
        "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        "ENGRAM_LEASE_SECONDS": LEASE_SECONDS,
        **composition_env(data, COMPOSITION),
    }


@pytest.mark.data_files
def test_a_reclaim_retires_an_older_format_and_lets_erasure_be_declared(tmp_path):
    """C18: the third run's data root keeps its records in the clear. Before
    a reclaim erasure on request is refused; after it the log holds none of
    the old records' strings, the declaration is accepted, and erasing a text
    the first record wrote leaves its body and its path nowhere."""
    import shutil

    from support import FIXTURES, Daemon
    from test_erase_line import scan

    build_binary()
    data = tmp_path / "data"
    shutil.copytree(FIXTURES / "third-slice-data" / "data", data)
    logs = {tenant: data / tenant / "log.jsonl" for tenant in ("tenant-a", "tenant-b")}
    strings = {tenant: old_strings(log) for tenant, log in logs.items()}
    assert "Alpha note about the harbor." in strings["tenant-a"]
    rules = {"rules": [{"layer": "domain", "retention": {"kind": "on_request"}}]}

    daemon = Daemon(data)
    try:
        client = Mcp(daemon.address)
        alpha = client.call("text_read", {"path": "notes/alpha.md"})["item"]["item_id"]
        code, message = code_of(client, "model_change", {"policy": rules})
        assert code == "erasure_unsupported", message
    finally:
        daemon.stop()

    ran = subprocess.run(
        [str(BINARY), "reclaim"],
        capture_output=True,
        text=True,
        env=data_env(data),
        timeout=120,
        check=False,
    )
    assert ran.returncode == 0, ran.stderr
    for tenant, kept in strings.items():
        held = b"".join(
            path.read_bytes()
            for path in (data / tenant / "log.jsonl", data / tenant / "log.baseline")
            if path.exists()
        )
        left = sorted(text for text in kept if text.encode() in held)
        assert left == [], (tenant, left)

    # The fixture's credentials read and write; erasing needs a holder of
    # every verb on the tenant, as its owner is.
    import json

    owner = {
        "name": "owner-a",
        "secret": "owner-a-secret",
        "tenant": "tenant-a",
        "principal": "owner-a",
        "kind": "human",
        "grants": [
            {"scope": "tenant", "verb": verb}
            for verb in ("read", "write", "define", "erase", "share")
        ],
    }
    daemon = Daemon(data, {"ENGRAM_TOKENS": json.dumps({"identities": [owner]})})
    try:
        client = Mcp(daemon.address, owner["secret"])
        proposed = client.call("model_change", {"policy": rules})
        assert proposed["outcome"] == "proposed", proposed
        client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})
        # The scan finds the text in a copy before the erasure, so finding
        # nothing afterwards says the copies were cleared.
        needles = [b"Alpha note about the harbor", b"notes/alpha.md"]
        before = scan(data, needles)
        assert all(before[needle] for needle in needles), before
        applied(client.call("item_erase", {"path": "notes/alpha.md"}))
        for tool, arguments in (
            ("text_read", {"item_id": alpha}),
            ("item_history", {"item_id": alpha}),
            ("item_locate", {"item_id": alpha, "version": 1, "range": {"start": 0, "end": 3}}),
        ):
            code, message = code_of(client, tool, arguments)
            assert code == "erased", (tool, message)
        assert client.call("item_list", {"prefix": "notes/alpha"})["items"] == []
        assert client.call("search", {"query": "harbor"})["hits"] == []
    finally:
        daemon.stop()
    after = scan(data, needles)
    assert after == {needle: [] for needle in needles}, after
    daemon = Daemon(data, {"ENGRAM_TOKENS": json.dumps({"identities": [owner]})})
    try:
        client = Mcp(daemon.address, owner["secret"])
        code, message = code_of(client, "text_read", {"item_id": alpha})
        assert code == "erased", message
    finally:
        daemon.stop()
    assert scan(data, needles) == {needle: [] for needle in needles}


def test_reclaim_sweeps_unreferenced_bytes_and_keeps_referenced_ones(home):
    """C21: an uncommitted upload past its grace period is swept by reclaim
    and submitting it afterwards answers `content_missing` with no dangling
    reference; an uncommitted upload within its grace period stays; bytes
    cited only by removed versions are swept; bytes cited by kept versions
    stay readable."""
    from test_erase_line import digest_of, put_bytes

    kept_bytes = b"C21 kept media bytes 9b2a"
    removed_bytes = b"C21 removed version bytes 3f4c"
    orphan_old = b"C21 uncommitted orphan past grace 7d1e"
    orphan_fresh = b"C21 uncommitted orphan within grace 5a8b"

    daemon, client = started(home)
    try:
        declare(client)
        token = daemon.run("token").stdout.strip()
        # A media item under `latest/`: version 1's bytes will be removed by
        # reclaim; version 2's bytes stay kept.
        put_bytes(daemon, removed_bytes, token)
        applied(
            client.call(
                "media_write",
                {
                    "path": "latest/m.bin",
                    "media_type": "application/octet-stream",
                    "size": len(removed_bytes),
                    "digest": digest_of(removed_bytes),
                },
            )
        )
        put_bytes(daemon, kept_bytes, token)
        applied(
            client.call(
                "media_write",
                {
                    "path": "latest/m.bin",
                    "media_type": "application/octet-stream",
                    "size": len(kept_bytes),
                    "digest": digest_of(kept_bytes),
                },
            )
        )
        # Also a kept item under `kept/` whose earlier version is still promised.
        kept_v1 = b"C21 kept version 1 bytes 11aa"
        kept_v2 = b"C21 kept version 2 bytes 22bb"
        for data_bytes in (kept_v1, kept_v2):
            put_bytes(daemon, data_bytes, token)
            applied(
                client.call(
                    "media_write",
                    {
                        "path": "kept/m.bin",
                        "media_type": "application/octet-stream",
                        "size": len(data_bytes),
                        "digest": digest_of(data_bytes),
                    },
                )
            )
        # Two uploaded-but-never-committed runs: one aged past grace, one fresh.
        put_bytes(daemon, orphan_old, token)
        put_bytes(daemon, orphan_fresh, token)
    finally:
        daemon.stop()

    blobs_dir = home / "data" / TENANT / "content" / "blobs"
    uploads_dir = home / "data" / TENANT / "content" / "uploads"
    before_blobs = sorted(p.name for p in blobs_dir.iterdir() if p.is_file())
    assert len(before_blobs) == 6, before_blobs

    old_time = time.time() - 7200
    # First reclaim with a 1-hour grace window: only `removed_bytes` (cited
    # solely by the removed v1 of `latest/m.bin`) is swept; both uncommitted
    # uploads remain because they are within the grace period.
    ran = reclaim(home, extra={"ENGRAM_UPLOAD_SECONDS": "3600"})
    assert ran.returncode == 0, ran.stderr
    after_first = sorted(p.name for p in blobs_dir.iterdir() if p.is_file())
    assert len(after_first) == 5, (before_blobs, after_first)
    # The removed version's upload slot was also dropped right away (not left
    # behind to advertise a deleted run during the 1-hour grace window).
    after_first_slots = sorted(p.name for p in uploads_dir.iterdir() if p.is_dir())
    assert len(after_first_slots) == 5, after_first_slots

    # Both uncommitted uploads survived the grace window: commit `orphan_fresh`
    # and keep `orphan_old` uncommitted to age out next.
    daemon, client = started(home)
    try:
        applied(
            client.call(
                "media_write",
                {
                    "path": "kept/fresh.bin",
                    "media_type": "application/octet-stream",
                    "size": len(orphan_fresh),
                    "digest": digest_of(orphan_fresh),
                },
            )
        )
        still_fresh = b"C21 second fresh upload within grace 6c9d"
    finally:
        daemon.stop()

    blobs_before_fresh = set(p.name for p in blobs_dir.iterdir() if p.is_file())
    slots_before_fresh = set(p.name for p in uploads_dir.iterdir() if p.is_dir())
    for p in blobs_dir.iterdir():
        os.utime(p, (old_time, old_time))
    for slot_dir in uploads_dir.iterdir():
        if slot_dir.is_dir():
            for child in slot_dir.rglob("*"):
                os.utime(child, (old_time, old_time))
            os.utime(slot_dir, (old_time, old_time))

    daemon, client = started(home)
    try:
        token = daemon.run("token").stdout.strip()
        put_bytes(daemon, still_fresh, token)
    finally:
        daemon.stop()

    new_blobs = set(p.name for p in blobs_dir.iterdir() if p.is_file()) - blobs_before_fresh
    new_slots = set(p.name for p in uploads_dir.iterdir() if p.is_dir()) - slots_before_fresh
    assert len(new_blobs) == 1 and len(new_slots) == 1, (new_blobs, new_slots)

    # Reclaim again with 3600s grace: `orphan_old` (backdated 2h) and a
    # stray aged blob with no upload slot are both swept even though no log
    # versions change, while `still_fresh` stays.
    stray = blobs_dir / "bstray00000000000000000000000001"
    stray.write_bytes(b"stray orphan without upload slot")
    os.utime(stray, (old_time, old_time))
    ran = reclaim(home, extra={"ENGRAM_UPLOAD_SECONDS": "3600"})
    assert ran.returncode == 0, ran.stderr
    assert not stray.exists(), "stray aged blob without upload slot should be swept"
    after_second = set(p.name for p in blobs_dir.iterdir() if p.is_file())
    # Kept: latest/m.bin v2, kept/m.bin v1 & v2, kept/fresh.bin, and still_fresh = 5.
    assert len(after_second) == 5, after_second
    assert new_blobs <= after_second, (new_blobs, after_second)

    daemon, client = started(home)
    try:
        # Committing the removed version's digest or the swept orphan is
        # refused as `content_missing` and leaves no dangling reference.
        for path_name, gone_bytes in (
            ("kept/dangling-removed.bin", removed_bytes),
            ("kept/dangling.bin", orphan_old),
        ):
            rejected = client.call(
                "media_write",
                {
                    "path": path_name,
                    "media_type": "application/octet-stream",
                    "size": len(gone_bytes),
                    "digest": digest_of(gone_bytes),
                },
            )
            assert rejected["outcome"] == "rejected", (path_name, rejected)
            assert [v["code"] for v in rejected["violations"]] == ["content_missing"], rejected
            stat_missing = client.call("media_stat", {"path": path_name})
            assert stat_missing["outcome"] == "not_found", stat_missing

        # The upload within grace can still be committed.
        applied(
            client.call(
                "media_write",
                {
                    "path": "kept/within-grace.bin",
                    "media_type": "application/octet-stream",
                    "size": len(still_fresh),
                    "digest": digest_of(still_fresh),
                },
            )
        )

        # Every kept version's bytes still read back intact over HTTP content GET.
        import uploads

        token = daemon.run("token").stdout.strip()
        for path_name, expected in (
            ("latest/m.bin", kept_bytes),
            ("kept/m.bin", kept_v2),
            ("kept/fresh.bin", orphan_fresh),
            ("kept/within-grace.bin", still_fresh),
        ):
            got = client.call(
                "media_read", {"path": path_name, "start": 0, "end": len(expected) - 1}
            )
            assert got["outcome"] == "served", (path_name, got)
            status, body_bytes = uploads.call(
                daemon.address, "GET", f"/content/{digest_of(expected)}", token=token
            )
            assert status == 200 and body_bytes == expected, (path_name, status, body_bytes)
        # And kept/m.bin version 1 still reads back intact.
        kept_item = client.call("media_stat", {"path": "kept/m.bin"})["item"]["item_id"]
        got_v1 = client.call(
            "media_read",
            {"item_id": kept_item, "version": 1, "start": 0, "end": len(kept_v1) - 1},
        )
        assert got_v1["outcome"] == "served", got_v1
        status, body_v1 = uploads.call(
            daemon.address, "GET", f"/content/{digest_of(kept_v1)}", token=token
        )
        assert status == 200 and body_v1 == kept_v1, (status, body_v1)
    finally:
        daemon.stop()
