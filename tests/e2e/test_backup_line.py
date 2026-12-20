"""End-to-end: a backup brings a destroyed data root back, checked item by item.

C19 and C20 on a real daemon over real files, on the composition under test.
A history of texts, a derived text, a node, two media items and two erasures
is backed up while the service runs and writes go on; backing up again into
the same directory adds only what is new. The data root is then destroyed,
the key role put back with `engramd keys restore` and the data with
`engramd restore`: every check passes, and a set of reads recorded at the
backup's position answers as it did. An item erased after the backup still
answers `erased` when the old data backup is restored with the current key
role. A restore to an earlier position equals the history at that position;
a restore into a data root that holds the tenant is refused; damage to any
item a restore checks is answered by name and leaves the tenant under
maintenance, and such a tenant is not backed up. `engramd verify` passes
a good tenant beside the service, changes no file, and names the item and
version whose original bytes are gone.
"""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import threading
import time

import pytest
from support import BINARY, COMPOSITION, Mcp, composition_env, without_address
from test_erase_line import scan
from test_media_line import digest_of, put_bytes
from test_reclaim_line import ReclaimDaemon, applied, positions, reclaim, started

TENANT = "default"

TASK = {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}
RULES = [
    {"layer": "prefix", "target": "erase/", "retention": {"kind": "on_request"}},
    {"layer": "prefix", "target": "latest/", "history": "latest"},
]

# Strings that appear nowhere else; a scan of a data backup finds none.
BODY = "The north beam is load bearing. Backup-line needle 3e9a."
FIELD = "backup-line node needle 6b0c"
TITLE = "backup-line title 1f7d"
GONE = "backup-line erased-after needle 8d2e"
MEDIA = b"backup-line original bytes 4c5f"
GONE_MEDIA = b"backup-line erased original bytes 9a1b"
LATER_MEDIA = b"backup-line later original bytes 2c7e"
# More than the one mebibyte a backup copies at a time.
LARGE_MEDIA = bytes(range(256)) * (3 * 1024 * 2)


def declare(client: Mcp) -> None:
    proposed = client.call("model_change", {"types": [TASK], "policy": {"rules": RULES}})
    assert proposed["outcome"] == "proposed", proposed
    client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})


def media(daemon: ReclaimDaemon, client: Mcp, path: str, data: bytes, title: str | None) -> dict:
    put_bytes(daemon, data, daemon.run("token").stdout.strip())
    arguments = {
        "path": path,
        "media_type": "application/octet-stream",
        "size": len(data),
        "digest": digest_of(data),
    }
    if title is not None:
        arguments["title"] = title
    return applied(client.call("media_write", arguments))


def head(client: Mcp) -> int:
    return client.call("changes", {"since": 0, "limit": 1})["head"]


def answer(client: Mcp, tool: str, arguments: dict) -> tuple[bool, dict]:
    """The answer to a read, as it is compared across a restore: a hit's
    score is a statistic of the keyword index, which a restore rebuilds from
    the log, so the hits are compared in order and without it."""
    is_error, reply = client.call_raw(tool, arguments)
    reply = without_address(reply)
    if tool == "search" and not is_error:
        reply = {
            **reply,
            "hits": [{k: v for k, v in hit.items() if k != "score"} for hit in reply["hits"]],
        }
    return is_error, reply


def record(client: Mcp, reads: list[tuple[str, dict]]) -> list[tuple[str, dict, bool, dict]]:
    """Each read with the answer it gets once the side-band has caught up."""
    indexed(client)
    return [(tool, arguments, *answer(client, tool, arguments)) for tool, arguments in reads]


def indexed(client: Mcp) -> None:
    """Wait until the keyword index has caught up with the log."""
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        is_error, reply = client.call_raw("search", {"query": "settled"})
        if not is_error and reply["coverage"]["readiness"] == "ready":
            return
        time.sleep(0.1)
    raise AssertionError("the keyword index did not catch up")


def replayed(client: Mcp, recorded: list[tuple[str, dict, bool, dict]]) -> list[str]:
    """The reads that answer otherwise than they were recorded."""
    indexed(client)
    differing = []
    for tool, arguments, is_error, reply in recorded:
        now = answer(client, tool, arguments)
        if now != (is_error, reply):
            called = f"{tool} {json.dumps(arguments, sort_keys=True)}"
            differing.append(f"{called}: recorded {(is_error, reply)}, now {now}")
    return differing


def run(home: pathlib.Path, *arguments: str) -> tuple[int, str, str]:
    """An operator command from the home directory."""
    env = {
        "PATH": os.environ["PATH"],
        "ENGRAM_HOME": str(home),
        "ENGRAM_LEASE_SECONDS": "1",
        **composition_env(home / "data", COMPOSITION),
    }
    done = subprocess.run(
        [str(BINARY), *arguments], capture_output=True, text=True, env=env, timeout=120, check=False
    )
    return done.returncode, done.stdout, done.stderr


def must(home: pathlib.Path, *arguments: str) -> str:
    code, out, err = run(home, *arguments)
    assert code == 0, (arguments, out, err)
    return out


def refused(home: pathlib.Path, *arguments: str) -> str:
    code, out, err = run(home, *arguments)
    assert code != 0, (arguments, out)
    return err


def through(said: str) -> int:
    found = re.search(r"through position (\d+)", said)
    assert found is not None, said
    return int(found.group(1))


def destroyed(home: pathlib.Path, keys: pathlib.Path) -> None:
    """The data root gone, and the key role put back from `keys`."""
    shutil.rmtree(home / "data")
    assert "keys restored into the key role" in must(home, "keys", "restore", "--from", str(keys))


def files(root: pathlib.Path) -> dict[str, bytes]:
    return {
        str(path.relative_to(root)): path.read_bytes()
        for path in sorted(root.rglob("*"))
        if path.is_file()
    }


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def test_a_backup_made_while_writing_restores_the_reads_it_was_taken_at(home, tmp_path):
    """C19: online and incremental; destroy, restore, the same reads; erased
    stays erased; an earlier position; a full data root is refused; no
    content in the data backup."""
    daemon, client = started(home)
    try:
        declare(client)
        first = applied(client.call("text_write", {"path": "notes/a.md", "body": "a one"}))
        applied(client.call("text_append", {"path": "notes/a.md", "addition": " two"}))
        applied(client.call("text_write", {"path": "notes/a.md", "body": BODY}))
        early_reads = [
            ("text_read", {"path": "notes/a.md"}),
            ("text_read", {"item_id": first["item_id"], "version": 1}),
            ("item_history", {"item_id": first["item_id"]}),
            ("item_list", {"prefix": "notes/"}),
        ]
        early = record(client, early_reads)
        early_head = head(client)
        applied(
            client.call(
                "text_write",
                {
                    "path": "notes/summary.md",
                    "body": "The beam carries the roof.",
                    "derived_from": {
                        "kind": "summary",
                        "processor": "agent-a",
                        "sources": [{"item_id": first["item_id"], "version": 1}],
                    },
                },
            )
        )
        applied(
            client.call(
                "graph_write",
                {
                    "nodes": [
                        {
                            "type": "task",
                            "key": "beam",
                            "fields": [{"name": "title", "type": "text", "value": FIELD}],
                        }
                    ]
                },
            )
        )
        media(daemon, client, "media/m.bin", MEDIA, TITLE)
        media(daemon, client, "media/large.bin", LARGE_MEDIA, None)
        before = applied(client.call("text_write", {"path": "erase/before.md", "body": "gone"}))
        applied(client.call("item_erase", {"path": "erase/before.md"}))
        after = applied(client.call("text_write", {"path": "erase/after.md", "body": GONE}))
        after_media = media(daemon, client, "erase/after.bin", GONE_MEDIA, None)

        # Writes go on while the first backup runs.
        out = tmp_path / "backup"
        stop = threading.Event()
        landed: list[int] = []

        def write_on() -> None:
            writer = Mcp(daemon.address, daemon.run("token").stdout.strip())
            while not stop.is_set():
                number = len(landed)
                applied(writer.call("text_write", {"path": f"later/w{number}.md", "body": "w"}))
                landed.append(number)

        writer = threading.Thread(target=write_on)
        writer.start()
        while len(landed) < 2:
            stop.wait(0.05)
        said = daemon.run("backup", "--out", str(out))
        stop.set()
        writer.join(timeout=30)
        assert said.returncode == 0, said.stderr
        reach = through(said.stdout)
        assert reach > early_head
        during = tmp_path / "during"
        shutil.copytree(out, during)
        held = files(out)
        # Writes after the backup: a record and a run of bytes it does not hold.
        applied(client.call("text_write", {"path": "later/after.md", "body": "after"}))
        media(daemon, client, "later/after.bin", LATER_MEDIA, None)

        reads = [
            ("text_read", {"path": "notes/a.md"}),
            ("text_read", {"item_id": first["item_id"], "version": 1}),
            ("item_history", {"item_id": first["item_id"]}),
            ("item_list", {"prefix": "notes/"}),
            ("item_list", {"prefix": "later/"}),
            ("search", {"query": "bearing"}),
            ("item_lineage", {"direction": "sources", "path": "notes/summary.md"}),
            ("node_read", {"node": {"type": "task", "key": "beam"}}),
            ("node_list", {"type": "task"}),
            ("media_stat", {"path": "media/m.bin"}),
            ("media_read", {"path": "media/m.bin", "start": 0, "end": 8}),
            ("media_stat", {"path": "media/large.bin"}),
            ("media_read", {"path": "media/large.bin", "start": 1048570, "end": 1048585}),
            ("text_read", {"item_id": before["item_id"]}),
        ]
        recorded = record(client, reads)
        assert recorded[-1][2] and recorded[-1][3]["code"] == "erased", recorded[-1]
        at = head(client)

        # Backing up again into the same directory adds only what is new.
        said = daemon.run("backup", "--out", str(out))
        assert said.returncode == 0, said.stderr
        assert through(said.stdout) == at
        again = files(out)
        changed = [name for name, data in held.items() if again.get(name) != data]
        assert all(name.endswith("manifest.json") for name in changed), changed
        added = sorted(set(again) - set(held))
        assert [name for name in added if "/records-" in name] == [
            f"{TENANT}/records-{reach + 1}-{at}.jsonl"
        ], added
        assert any("/blobs/" in name for name in added), added

        listed = {(run["item"], run["version"]) for run in manifest_of(out)["runs"]}
        assert {(after_media["item_id"], 1)} <= listed, listed
        assert any(version == 1 for _, version in listed), listed

        hits = scan(
            out,
            [
                BODY.encode(),
                b"notes/a.md",
                FIELD.encode(),
                TITLE.encode(),
                GONE.encode(),
                MEDIA,
                LATER_MEDIA,
                digest_of(MEDIA).split(":")[1].encode(),
            ],
        )
        assert all(found == [] for found in hits.values()), hits

        # Erased after the backup.
        applied(client.call("item_erase", {"path": "erase/after.md"}))
        applied(client.call("item_erase", {"path": "erase/after.bin"}))
    finally:
        daemon.stop()
    keys = tmp_path / "keys.bak"
    must(home, "keys", "backup", "--out", str(keys))

    # The data without the key role answers by name, and the tenant waits.
    shutil.rmtree(home / "data")
    said = refused(home, "restore", "--from", str(out))
    assert "KeysUnavailable" in said, said
    assert "keys restored into the key role" in must(home, "keys", "restore", "--from", str(keys))
    said = must(home, "restore", "--from", str(out))
    assert through(said) == at, said

    daemon, client = started(home)
    try:
        assert replayed(client, recorded) == []
        for tool, item in (
            ("text_read", after["item_id"]),
            ("media_stat", after_media["item_id"]),
        ):
            is_error, answer = client.call_raw(tool, {"item_id": item})
            assert is_error and answer["code"] == "erased", (tool, answer)
        said = refused(home, "restore", "--from", str(out))
        assert "NotEmpty" in said, said
    finally:
        daemon.stop()
    said = refused(home, "restore", "--from", str(out))
    assert "NotEmpty" in said and "reaches position" in said, said

    # An earlier position: the history as it stood there.
    destroyed(home, keys)
    said = must(home, "restore", "--from", str(out), "--to", str(early_head))
    assert through(said) == early_head, said
    daemon, client = started(home)
    try:
        assert replayed(client, early) == []
        assert head(client) == early_head
    finally:
        daemon.stop()

    # The backup taken while writes went on restores too.
    destroyed(home, keys)
    said = must(home, "restore", "--from", str(during))
    daemon, client = started(home)
    try:
        assert head(client) == through(said)
        listed = client.call("item_list", {"prefix": "later/"})["items"]
        assert len(listed) >= 2, listed
        assert client.call("text_read", {"path": "notes/a.md"})["item"]["body"] == BODY
    finally:
        daemon.stop()


def test_a_backup_of_a_reclaimed_tenant_restores_from_its_baseline(home, tmp_path):
    """C19: the baseline is backed up and installed into an empty log; a
    target before it is refused, one at its reach and one at the backup's
    reach are not; a directory holding a backup from before the reclaim is
    backed up into afresh; verify reads the log from the baseline on."""
    out = tmp_path / "backup"
    daemon, client = started(home)
    try:
        declare(client)
        item = applied(client.call("text_write", {"path": "latest/a.md", "body": "one"}))
        applied(client.call("text_write", {"path": "latest/a.md", "body": "two"}))
        applied(client.call("text_write", {"path": "latest/a.md", "body": "three"}))
        said = daemon.run("backup", "--out", str(out))
        assert said.returncode == 0, said.stderr
        assert manifest_of(out)["baseline"] is None
    finally:
        daemon.stop()
    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    assert "verified through position" in must(home, "verify")
    daemon, client = started(home)
    try:
        applied(client.call("text_write", {"path": "latest/b.md", "body": "b"}))
        recorded = record(
            client,
            [
                ("text_read", {"path": "latest/a.md"}),
                ("text_read", {"item_id": item["item_id"], "version": 1}),
                ("text_read", {"path": "latest/b.md"}),
                ("item_list", {"prefix": "latest/"}),
            ],
        )
        said = daemon.run("backup", "--out", str(out))
        assert said.returncode == 0, said.stderr
        reach = through(said.stdout)
    finally:
        daemon.stop()
    # The backup from before the reclaim was set aside, not built on.
    manifest = manifest_of(out)
    baseline = manifest["baseline"]
    assert baseline is not None and baseline["id"].startswith("reclaim-"), manifest
    assert [run["from"] for run in manifest["records"]] == [baseline["through"] + 1], manifest
    assert "verified through position" in must(home, "verify")
    keys = tmp_path / "keys.bak"
    must(home, "keys", "backup", "--out", str(keys))
    destroyed(home, keys)
    said = refused(home, "restore", "--from", str(out), "--to", "1")
    assert "before the baseline's reach" in said, said
    said = refused(home, "restore", "--from", str(out), "--to", str(reach + 1))
    assert f"cannot be restored to {reach + 1}" in said, said
    said = must(home, "restore", "--from", str(out), "--to", str(baseline["through"]))
    assert through(said) == baseline["through"], said
    destroyed(home, keys)
    said = must(home, "restore", "--from", str(out), "--to", str(reach))
    assert through(said) == reach, said
    daemon, client = started(home)
    try:
        assert replayed(client, recorded) == []
    finally:
        daemon.stop()


def manifest_of(out: pathlib.Path) -> dict:
    lines = (out / TENANT / "manifest.json").read_text(encoding="utf-8").splitlines()
    return json.loads(lines[0])


def manifest_put(out: pathlib.Path, manifest: dict) -> None:
    line = json.dumps(manifest, sort_keys=True, separators=(",", ":"))
    checksum = "sha256:" + hashlib.sha256(line.encode()).hexdigest()
    (out / TENANT / "manifest.json").write_text(f"{line}\n{checksum}\n", encoding="utf-8")


def refiled(out: pathlib.Path, name: str) -> None:
    """The manifest made to agree with the file `name` as it now is."""
    manifest = manifest_of(out)
    data = (out / TENANT / name).read_bytes()
    for entry in manifest["files"]:
        if entry["name"] == name:
            entry["bytes"] = len(data)
            entry["sha256"] = "sha256:" + hashlib.sha256(data).hexdigest()
    manifest_put(out, manifest)


def named(out: pathlib.Path, prefix: str) -> str:
    names = [entry["name"] for entry in manifest_of(out)["files"]]
    [name] = [name for name in names if name.startswith(prefix)]
    return name


def flip(path: pathlib.Path, at: int) -> None:
    data = bytearray(path.read_bytes())
    data[at] ^= 0x01
    path.write_bytes(bytes(data))


def damage_manifest(out: pathlib.Path) -> None:
    path = out / TENANT / "manifest.json"
    text = path.read_text(encoding="utf-8")
    path.write_text(text.replace('"tenant"', '"tenanu"', 1), encoding="utf-8")


def damage_manifest_checksum(out: pathlib.Path) -> None:
    path = out / TENANT / "manifest.json"
    line, checksum = path.read_text(encoding="utf-8").splitlines()
    path.write_text(line.replace("{", "{ ", 1) + "\n" + checksum + "\n", encoding="utf-8")


def damage_format(out: pathlib.Path) -> None:
    manifest = manifest_of(out)
    manifest["format"] = 99
    manifest_put(out, manifest)


def damage_file_missing(out: pathlib.Path) -> None:
    (out / TENANT / named(out, "records-")).unlink()


def damage_file_checksum(out: pathlib.Path) -> None:
    flip(out / TENANT / named(out, "blobs/"), 0)


def damage_record_checksum(out: pathlib.Path) -> None:
    name = named(out, "records-")
    path = out / TENANT / name
    lines = path.read_bytes().split(b"\n")
    at = lines[1].index(b'"checksum":"sha256:') + len(b'"checksum":"sha256:')
    digit = b"1" if lines[1][at : at + 1] == b"0" else b"0"
    lines[1] = lines[1][:at] + digit + lines[1][at + 1 :]
    path.write_bytes(b"\n".join(lines))
    refiled(out, name)


def damage_record_gap(out: pathlib.Path) -> None:
    name = named(out, "records-")
    path = out / TENANT / name
    lines = path.read_bytes().split(b"\n")
    del lines[1]
    path.write_bytes(b"\n".join(lines))
    refiled(out, name)


def damage_record_tail(out: pathlib.Path) -> None:
    name = named(out, "records-")
    path = out / TENANT / name
    lines = path.read_bytes().split(b"\n")
    del lines[-2]
    path.write_bytes(b"\n".join(lines))
    refiled(out, name)


def damage_content_missing(out: pathlib.Path) -> None:
    name = named(out, "blobs/")
    (out / TENANT / name).unlink()
    manifest = manifest_of(out)
    manifest["files"] = [entry for entry in manifest["files"] if entry["name"] != name]
    manifest_put(out, manifest)


def damage_content_corrupt(out: pathlib.Path) -> None:
    name = named(out, "blobs/")
    path = out / TENANT / name
    flip(path, path.stat().st_size - 1)
    refiled(out, name)


DAMAGE = {
    "manifest": (damage_manifest, "BackupCorrupt", "manifest"),
    "manifest_checksum": (damage_manifest_checksum, "BackupCorrupt", "its own checksum"),
    "format": (damage_format, "BackupTooNew", "format 99"),
    "file_missing": (damage_file_missing, "BackupCorrupt", "records-"),
    "file_checksum": (damage_file_checksum, "BackupCorrupt", "blobs/"),
    "record_checksum": (damage_record_checksum, "BackupCorrupt", "position 2 fails its check"),
    "record_gap": (damage_record_gap, "BackupCorrupt", "position 2 is missing"),
    "record_tail": (damage_record_tail, "BackupCorrupt", "ends at position"),
    "keys": (None, "KeysUnavailable", "engramd keys restore"),
    "content_missing": (damage_content_missing, "ContentMissing", "version 1"),
    "content_corrupt": (damage_content_corrupt, "ContentCorrupt", "version 1"),
}


@pytest.mark.parametrize("row", list(DAMAGE))
def test_each_damage_to_a_backup_is_answered_by_name(home, tmp_path, row):
    """C19: each row of totalization table nine, from a good backup with one
    thing damaged; the tenant stays under maintenance."""
    damage, code, detail = DAMAGE[row]
    daemon, client = started(home)
    try:
        applied(client.call("text_write", {"path": "notes/a.md", "body": "one"}))
        applied(client.call("text_write", {"path": "notes/b.md", "body": "two"}))
        item = media(daemon, client, "media/m.bin", MEDIA, None)
        out = tmp_path / "backup"
        said = daemon.run("backup", "--out", str(out))
        assert said.returncode == 0, said.stderr
    finally:
        daemon.stop()
    keys = tmp_path / "keys.bak"
    must(home, "keys", "backup", "--out", str(keys))
    shutil.rmtree(home / "data")
    if damage is not None:
        assert "keys restored into the key role" in must(
            home, "keys", "restore", "--from", str(keys)
        )
        damage(out)
    said = refused(home, "restore", "--from", str(out))
    assert f"{code}:" in said, said
    assert detail in said, said
    if code.startswith("Content"):
        assert item["item_id"] in said, said
        other = tmp_path / "other"
        shutil.copytree(out, other)
        said = refused(home, "restore", "--from", str(other))
        assert "NotEmpty" in said and "something else" in said, said
        # The same backup again, still damaged: the records it put back are
        # not put back twice, and it is refused for the same bytes.
        said = refused(home, "restore", "--from", str(out))
        assert f"{code}:" in said and item["item_id"] in said, said
        assert "past position" not in said, said
        # A tenant left part of the way through a restore is not backed up.
        said = refused(home, "backup", "--out", str(tmp_path / "half"))
        assert "is under maintenance and is not backed up" in said, said
        assert not (tmp_path / "half" / TENANT / "manifest.json").exists()
    if code in ("BackupCorrupt", "BackupTooNew", "KeysUnavailable") and damage is not None:
        assert positions(home) == [], "nothing is installed"
    if damage is None:
        # Put the keys back and the same backup goes on.
        must(home, "keys", "restore", "--from", str(keys))
        must(home, "restore", "--from", str(out))
        return
    daemon, client = started(home)
    try:
        is_error, answer = client.call_raw("text_read", {"path": "notes/a.md"})
        assert is_error and answer["code"] == "maintenance", answer
        assert code in answer["message"], answer
    finally:
        daemon.stop()


def test_verify_passes_beside_the_service_and_names_a_missing_original(home):
    """C20: a good tenant passes while served; verify changes no file; a
    deleted original names its item and version."""
    daemon, client = started(home)
    try:
        applied(client.call("text_write", {"path": "notes/a.md", "body": "one"}))
        item = media(daemon, client, "media/m.bin", MEDIA, None)
        said = daemon.run("verify")
        assert said.returncode == 0, said.stderr
        assert "verified through position" in said.stdout, said.stdout
    finally:
        daemon.stop()
    held = files(home / "data")
    assert "verified through position" in must(home, "verify")
    assert files(home / "data") == held
    [blob] = sorted((home / "data" / TENANT / "content" / "blobs").iterdir())
    blob.unlink()
    said = refused(home, "verify")
    assert "ContentMissing" in said, said
    assert item["item_id"] in said and "version 1" in said, said


@pytest.mark.data_files
def test_verify_names_a_damaged_record_of_a_reclaimed_log(home):
    """C20: verify reads the log from the baseline on, record by record: a
    reclaimed tenant passes, and one record changed after the baseline is
    named by its position."""
    daemon, client = started(home)
    try:
        declare(client)
        applied(client.call("text_write", {"path": "latest/a.md", "body": "one"}))
        applied(client.call("text_write", {"path": "latest/a.md", "body": "two"}))
    finally:
        daemon.stop()
    ran = reclaim(home)
    assert ran.returncode == 0, ran.stderr
    daemon, client = started(home)
    try:
        for number in range(3):
            applied(client.call("text_write", {"path": f"later/{number}.md", "body": "w"}))
    finally:
        daemon.stop()
    assert "verified through position" in must(home, "verify")
    log = home / "data" / TENANT / "log.jsonl"
    lines = log.read_bytes().split(b"\n")
    first = json.loads(lines[0])["position"]
    at = lines[0].index(b'"checksum":"sha256:') + len(b'"checksum":"sha256:')
    digit = b"1" if lines[0][at : at + 1] == b"0" else b"0"
    lines[0] = lines[0][:at] + digit + lines[0][at + 1 :]
    log.write_bytes(b"\n".join(lines))
    said = refused(home, "verify")
    assert "BackupCorrupt" in said and f"position {first}" in said, said


def test_export_writes_readable_files_matching_the_face_without_erased_items(home, tmp_path):
    """C20 export half: texts by path, media as original bytes, declared
    types/nodes/edges one JSON object per line; deleted and erased items
    absent (byte scan clean); runs beside a serving process without modifying
    the data root; refuses a non-empty output directory."""
    edge_type = {
        "kind": "edge",
        "name": "depends_on",
        "from": ["task"],
        "to": ["task"],
    }
    daemon, client = started(home)
    try:
        proposed = client.call(
            "model_change", {"types": [TASK, edge_type], "policy": {"rules": RULES}}
        )
        assert proposed["outcome"] == "proposed", proposed
        client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})

        applied(client.call("text_write", {"path": "notes/a.md", "body": BODY}))
        applied(client.call("text_write", {"path": "notes/deleted.md", "body": "deleted body"}))
        applied(client.call("item_delete", {"path": "notes/deleted.md"}))
        applied(client.call("text_write", {"path": "erase/secret.md", "body": GONE}))
        applied(client.call("item_erase", {"path": "erase/secret.md"}))

        media(daemon, client, "media/m.bin", MEDIA, TITLE)
        media(daemon, client, "erase/secret.bin", GONE_MEDIA, None)
        applied(client.call("item_erase", {"path": "erase/secret.bin"}))

        applied(
            client.call(
                "graph_write",
                {
                    "nodes": [
                        {
                            "type": "task",
                            "key": "beam",
                            "fields": [{"name": "title", "type": "text", "value": FIELD}],
                        },
                        {
                            "type": "task",
                            "key": "roof",
                            "fields": [{"name": "title", "type": "text", "value": "Roof"}],
                        },
                    ],
                    "edges": [
                        {
                            "type": "depends_on",
                            "from": {"type": "task", "key": "roof"},
                            "to": {"type": "task", "key": "beam"},
                        }
                    ],
                },
            )
        )

        # Capture what the MCP read face serves for comparison.
        face_text = client.call("text_read", {"path": "notes/a.md"})["item"]["body"]
        face_types = [t for t in client.call("type_list", {})["types"] if not t["builtin"]]
        beam = client.call("node_read", {"node": {"type": "task", "key": "beam"}})["item"]
        roof = client.call("node_read", {"node": {"type": "task", "key": "roof"}})["item"]
        face_edges = client.call(
            "graph_walk",
            {"from": {"id": roof["item_id"]}, "direction": "out", "depth": 1},
        )["edges"]

        # Export while the daemon is serving.
        out = tmp_path / "exported"
        said = daemon.run("export", "--out", str(out))
        assert said.returncode == 0, said.stderr
        assert "exported at position" in said.stdout, said.stdout
    finally:
        daemon.stop()

    # Exporting into the same non-empty directory is refused by name.
    refusal = refused(home, "export", "--out", str(out))
    assert "ExportNotEmpty" in refusal, refusal

    # Exporting with the daemon stopped changes no file in the data root.
    held = files(home / "data")
    out2 = tmp_path / "exported-stopped"
    assert "exported at position" in must(home, "export", "--out", str(out2))
    assert files(home / "data") == held

    domain_dir = out / TENANT / "default"
    # Text and media files match the face byte-for-byte.
    assert (domain_dir / "items" / "notes" / "a.md").read_text(encoding="utf-8") == face_text
    assert (domain_dir / "items" / "media" / "m.bin").read_bytes() == MEDIA
    # Deleted and erased items are absent.
    assert not (domain_dir / "items" / "notes" / "deleted.md").exists()
    assert not (domain_dir / "items" / "erase" / "secret.md").exists()
    assert not (domain_dir / "items" / "erase" / "secret.bin").exists()

    # Declared types, nodes, and edges match one JSON object per line.
    exported_types = [
        json.loads(line)
        for line in (domain_dir / "types.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert exported_types == face_types, (exported_types, face_types)

    exported_nodes = [
        json.loads(line)
        for line in (domain_dir / "nodes.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert {n["key"]: n["fields"] for n in exported_nodes} == {
        "beam": beam["fields"],
        "roof": roof["fields"],
    }
    assert {n["item_id"] for n in exported_nodes} == {beam["item_id"], roof["item_id"]}

    exported_edges = [
        json.loads(line)
        for line in (domain_dir / "edges.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert len(exported_edges) == len(face_edges) == 1, (exported_edges, face_edges)
    assert exported_edges[0]["type"] == "depends_on"
    assert exported_edges[0]["from"] == roof["item_id"]
    assert exported_edges[0]["to"] == beam["item_id"]

    # Byte scan over the entire export finds none of the erased content.
    hits = scan(out, [GONE.encode(), GONE_MEDIA, b"erase/secret.md", b"erase/secret.bin"])
    assert all(found == [] for found in hits.values()), hits

    # The completion manifest is written last and summarizes the exported tenant.
    summary = json.loads((out / "export.json").read_text(encoding="utf-8"))
    assert len(summary["tenants"]) == 1, summary
    assert summary["tenants"][0]["tenant"] == TENANT
    assert summary["tenants"][0]["texts"] == 1
    assert summary["tenants"][0]["media"] == 1
    assert summary["tenants"][0]["types"] == 2
    assert summary["tenants"][0]["nodes"] == 2
    assert summary["tenants"][0]["edges"] == 1

    # Exporting a tenant under maintenance is refused by name.
    from test_maintenance_line import put_mark

    put_mark(home / "data", TENANT, "restore in progress")
    out_marked = tmp_path / "exported-marked"
    refused_mark = refused(home, "export", "--out", str(out_marked))
    assert "under maintenance" in refused_mark, refused_mark
    assert not (out_marked / "export.json").exists()
