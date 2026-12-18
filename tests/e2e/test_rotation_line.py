"""Rotation and the key role's backup, through the real daemon.

C11 of the eleventh run. A backup of the key role is taken; one item is
erased; the master key is rotated and the earlier one destroyed. Afterwards
the earlier backup and the current key file open nothing: the erasure is
permanent, and `describe` says so. A rotation a killed run left half done is
finished by a rerun rather than started over. A backup made after the
rotation puts the key role back into an emptied one, and every item that was
not erased still reads.

The state a killed rotation leaves is written into the key file by the test
where a kill would race: the file names a new current master and the keys
are still wrapped by the earlier one, which is exactly what `rotate` writes
before it rewraps. On the file composition the daemon must be stopped for a
rotation; on SQLite it keeps serving and writing through one.
"""

from __future__ import annotations

import json
import os
import pathlib
import re
import sqlite3
import subprocess
import time

import pytest
from support import BINARY, COMPOSITION, Mcp, build_binary, composition_env
from test_erase_line import EraseDaemon, applied, declare_on_request

KEEP = "The roof rests on the east wall. Rotation needle 3d0a."
GONE = "About the east wall's builder. Rotation needle b6e2."


def key_file(home: pathlib.Path) -> pathlib.Path:
    """Where the daemon keeps its master keys for a home under test."""
    return home / "data.keys"


def held(home: pathlib.Path) -> dict:
    """The master key file as it stands."""
    return json.loads(key_file(home).read_text(encoding="utf-8"))


def current_entry(file: dict) -> dict:
    """The master key file's entry for its current master."""
    return next(entry for entry in file["keys"] if entry["id"] == file["current"])


def started(home: pathlib.Path) -> tuple[EraseDaemon, Mcp]:
    """A daemon from `home` and a client holding its first write token."""
    server = EraseDaemon(home)
    return server, Mcp(server.address, server.run("token").stdout.strip())


def command(home: pathlib.Path, *arguments: str) -> subprocess.CompletedProcess[str]:
    """One run of the daemon for a command, to its end."""
    build_binary()
    env = {
        "PATH": os.environ["PATH"],
        "ENGRAM_HOME": str(home),
        "ENGRAM_BIND": "127.0.0.1:0",
        **composition_env(home / "data", COMPOSITION),
    }
    return subprocess.run(
        [str(BINARY), *arguments], capture_output=True, text=True, env=env, timeout=60
    )


def must_run(home: pathlib.Path, *arguments: str) -> subprocess.CompletedProcess[str]:
    """One command that must succeed."""
    done = command(home, *arguments)
    assert done.returncode == 0, done.stderr
    return done


def refused(home: pathlib.Path, *arguments: str) -> str:
    """One command that must refuse; everything it said."""
    done = command(home, *arguments)
    assert done.returncode != 0, done.stdout
    return done.stdout + done.stderr


def an_interrupted_rotation(home: pathlib.Path) -> str:
    """Write the file a rotation killed after its save leaves: a new master
    current, the keys still wrapped by the earlier one. Answers its name."""
    file = held(home)
    made = f"mk-{'ab' * 8}"
    file["keys"].append({"id": made, "created_unix": int(time.time()), "secret": "cd" * 32})
    file["current"] = made
    key_file(home).write_text(json.dumps(file), encoding="utf-8")
    return made


def empty_key_role(home: pathlib.Path) -> None:
    """Take every key out of the key role, leaving the data as it is."""
    data = home / "data"
    if COMPOSITION == "file":
        for path in sorted(data.glob("*/keys.jsonl")):
            path.unlink()
        return
    connection = sqlite3.connect(data / "engram.db")
    try:
        connection.execute("DELETE FROM keys")
        connection.commit()
    finally:
        connection.close()


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def test_a_rotation_is_refused_while_the_service_serves_and_backup_is_not(home):
    """C11 on the file composition: rotate names the stop it needs; backup
    and status run beside the serving process."""
    build_binary()
    server, client = started(home)
    try:
        applied(client.call("text_write", {"path": "keep.md", "body": KEEP}))
        if COMPOSITION == "file":
            said = server.run("keys", "rotate")
            assert said.returncode != 0, said.stdout
            assert "stop it before rotating the master key" in said.stderr, said.stderr
        backup = server.run("keys", "backup", "--out", str(home / "beside.bak"))
        assert backup.returncode == 0, backup.stderr
        assert (home / "beside.bak").is_file()
        status = server.run("keys", "status")
        assert status.returncode == 0, status.stderr
        assert "key role:" in status.stdout
    finally:
        server.stop()


def test_a_rotation_finishes_a_killed_run_and_makes_the_erasure_permanent(home):
    """C11: the earlier backup opens nothing once the master that wrapped it
    is destroyed, and describe counts the erasure as permanent."""
    build_binary()
    server, client = started(home)
    declare_on_request(client)
    applied(client.call("text_write", {"path": "keep.md", "body": KEEP}))
    applied(client.call("text_write", {"path": "gone.md", "body": GONE}))
    applied(client.call("item_erase", {"path": "gone.md"}))

    before = client.call("describe", {})["keys"]
    earlier = before["master"]
    assert before["not_permanent_erasures"] == 1, before
    assert before["rotated_unix"] is not None, before
    assert before["period_days"] == 30, before
    assert before["rotation_due"] is False, before

    old = home / "old-keys.bak"
    server.stop()
    must_run(home, "keys", "backup", "--out", str(old))

    # A rotation that died after writing the new master: the keys are still
    # wrapped by the earlier one.
    current = an_interrupted_rotation(home)
    assert current != earlier

    said = refused(home, "keys", "retire", earlier)
    assert "KeysStillWrapped" in said and earlier in said, said
    count = re.search(r"KeysStillWrapped: (\d+) keys", said)
    assert count is not None, said
    wrapped = int(count.group(1))
    assert wrapped > 0, said
    said = refused(home, "keys", "retire", current)
    assert "KeyIsCurrent" in said, said

    finished = must_run(home, "keys", "rotate")
    said = finished.stdout
    assert "finishing a rotation an earlier run did not complete" in said, said
    assert f"({wrapped} keys under an earlier master)" in finished.stdout, finished.stdout
    assert "keys rewrapped" in finished.stdout, finished.stdout
    file = held(home)
    assert file["current"] == current, file
    assert len(file["keys"]) == 2, file

    destroyed = must_run(home, "keys", "retire", earlier)
    assert earlier in destroyed.stdout and "is destroyed" in destroyed.stdout, destroyed.stdout

    said = refused(home, "keys", "restore", "--from", str(old))
    assert "KeysUnavailable" in said, said
    assert f"wrapped under {earlier}, which the key file no longer holds" in said, said

    again, client = started(home)
    try:
        after = client.call("describe", {})["keys"]
        assert after["master"] == current, after
        assert after["not_permanent_erasures"] == 0, after
        assert after["rotated_unix"] == current_entry(file)["created_unix"], after
        keep = client.call("text_read", {"path": "keep.md"})
        assert keep["outcome"] == "served", keep
        assert keep["item"]["body"] == KEEP, keep
        gone = client.call("text_read", {"path": "gone.md"})
        assert gone["outcome"] == "not_found", gone
    finally:
        again.stop()

    # A backup made after the rotation puts the key role back into an empty
    # one, and what was not erased reads.
    fresh = home / "new-keys.bak"
    must_run(home, "keys", "backup", "--out", str(fresh))
    empty_key_role(home)
    restored = must_run(home, "keys", "restore", "--from", str(fresh))
    assert "keys restored into the key role" in restored.stdout, restored.stdout

    last, client = started(home)
    try:
        keep = client.call("text_read", {"path": "keep.md"})
        assert keep["outcome"] == "served", keep
        assert keep["item"]["body"] == KEEP, keep
        gone = client.call("text_read", {"path": "gone.md"})
        assert gone["outcome"] == "not_found", gone
        # The mark restored from the backup still names the master that
        # wrapped the erased key: that master is gone, so the erasure is
        # permanent, not a mark that can never be counted.
        keys = client.call("describe", {})["keys"]
        assert keys["not_permanent_erasures"] == 0, keys
    finally:
        last.stop()

    # Past the period, describe says a rotation is due.
    file = held(home)
    current_entry(file)["created_unix"] -= 31 * 86_400
    key_file(home).write_text(json.dumps(file), encoding="utf-8")
    overdue, client = started(home)
    try:
        keys = client.call("describe", {})["keys"]
        assert keys["rotation_due"] is True, keys
        assert keys["rotated_unix"] == current_entry(file)["created_unix"], keys
    finally:
        overdue.stop()


@pytest.mark.skipif(COMPOSITION != "sqlite", reason="SQLite serves through a rotation")
def test_a_rotation_beside_the_serving_process_is_reported_by_its_describe(home):
    """C11 on SQLite: the service stays up and writes through the rotation,
    and describe reports the new master without a restart."""
    build_binary()
    server, client = started(home)
    try:
        applied(client.call("text_write", {"path": "keep.md", "body": KEEP}))
        before = client.call("describe", {})["keys"]["master"]
        rotated = server.run("keys", "rotate")
        assert rotated.returncode == 0, rotated.stderr
        after = client.call("describe", {})["keys"]
        assert after["master"] != before, (before, after)
        applied(
            client.call("text_write", {"path": "written-during.md", "body": "after the rotation"})
        )
        read = client.call("text_read", {"path": "written-during.md"})
        assert read["outcome"] == "served", read
    finally:
        server.stop()


@pytest.mark.skipif(COMPOSITION != "sqlite", reason="SQLite serves through a rotation")
def test_what_is_written_after_a_rotation_beside_the_service_survives_the_retirement(home):
    """C11 on SQLite: a write between the rotation and the retirement is
    wrapped by the new master, so destroying the earlier one loses nothing."""
    build_binary()
    server, client = started(home)
    try:
        applied(client.call("text_write", {"path": "before.md", "body": KEEP}))
        earlier = held(home)["current"]
        rotated = server.run("keys", "rotate")
        assert rotated.returncode == 0, rotated.stderr
        applied(client.call("text_write", {"path": "after.md", "body": "written after"}))
    finally:
        server.stop()
    retired = command(home, "keys", "retire", earlier)
    assert retired.returncode == 0, retired.stdout + retired.stderr
    again, client = started(home)
    try:
        for path, body in (("before.md", KEEP), ("after.md", "written after")):
            read = client.call("text_read", {"path": path})
            assert read["outcome"] == "served", (path, read)
            assert read["item"]["body"] == body, (path, read)
    finally:
        again.stop()


def test_a_retirement_is_refused_while_the_service_serves(home):
    """C11: destroying a master waits for the service to stop: a running
    writer may still be wrapping a key by it."""
    build_binary()
    server, client = started(home)
    applied(client.call("text_write", {"path": "keep.md", "body": KEEP}))
    earlier = held(home)["current"]
    server.stop()
    must_run(home, "keys", "rotate")
    again, _ = started(home)
    try:
        said = again.run("keys", "retire", earlier)
        assert said.returncode != 0, said.stdout
        assert "stop it before destroying a master key" in said.stderr, said.stderr
        assert earlier in [entry["id"] for entry in held(home)["keys"]], "nothing was destroyed"
    finally:
        again.stop()
