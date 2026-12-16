"""The log keeps no content in the clear, through the real daemon.

The log half of C5 of the eleventh run. After a text is written, appended
to, edited and moved, and a node with a key and a text field is written,
the log the composition keeps (the file directory's `log.jsonl`, or the
`log` table of the SQLite database) holds none of the content: not the
body, not the paths, not the intent, not the node's key or field value, in
any of three spellings. Every record is of format 5, and its checksum is
checked without a key. `engramd records` prints the records opened, with
the content back in its place; that output is also what shows the scan
can see the strings it is asked not to find.
"""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import sqlite3
import subprocess
import threading

import processes
from support import (
    BINARY,
    COMPOSITION,
    TOKENS,
    Daemon,
    Mcp,
    build_binary,
    composition_env,
    split_log_line,
)

BODY = "the vault opens at moonrise 7319"
ADDITION = "bring the brass lantern 4402"
EDITED = "the vault opens at noon 7319"
FIRST_PATH = "secrets/vault-plan-5521.md"
MOVED_PATH = "secrets/moved-plan-8830.md"
# The face names the tool as the intent of what it writes.
INTENT = "tool:text_write"
NODE_KEY = "keeper-of-keys-9917"
FIELD_VALUE = "Wilhelmina Quartermain 2208"

CONTENT = [
    BODY,
    ADDITION,
    FIRST_PATH,
    MOVED_PATH,
    INTENT,
    "tool:item_move",
    NODE_KEY,
    FIELD_VALUE,
]


def spellings(text: str) -> list[bytes]:
    """The ways a string could sit in a file: its bytes, as lowercase hex,
    and reversed."""
    raw = text.encode()
    return [raw, raw.hex().encode(), raw[::-1]]


def log_bytes(data_root: pathlib.Path) -> list[bytes]:
    """What the composition keeps of the tenant's log: each line, or each
    row's record bytes."""
    if COMPOSITION == "file":
        return (data_root / "tenant-a" / "log.jsonl").read_bytes().splitlines()
    database = sqlite3.connect(f"file:{data_root / 'engram.db'}?mode=ro", uri=True, timeout=5)
    try:
        rows = database.execute(
            "SELECT format, position, operation, checksum, bytes FROM log WHERE tenant = ? "
            "ORDER BY position",
            ("tenant-a",),
        ).fetchall()
    finally:
        database.close()
    lines = []
    for format_, position, operation, checksum, record in rows:
        header = {"format": format_, "position": position, "checksum": checksum}
        if operation is not None:
            header["operation_id"] = operation
        head = json.dumps(header, separators=(",", ":"))[:-1]
        lines.append(head.encode() + b',"record":' + bytes(record) + b"}")
    return lines


def applied(result: dict) -> dict:
    """The receipt of a write that was applied."""
    assert result["outcome"] == "applied", result
    return result["receipt"]


def write_everything(client: Mcp) -> None:
    """A text written, appended to, edited and moved, and a node with a key
    and a text field."""
    written = applied(client.call("text_write", {"path": FIRST_PATH, "body": BODY}))
    applied(client.call("text_append", {"path": FIRST_PATH, "addition": " " + ADDITION}))
    reading = client.call("text_read", {"item_id": written["item_id"]})
    applied(
        client.call(
            "text_edit",
            {
                "item_id": written["item_id"],
                "based_on": reading["item"]["version"],
                "edits": [{"old_text": "moonrise", "new_text": "noon"}],
            },
        )
    )
    applied(client.call("item_move", {"from": FIRST_PATH, "to": MOVED_PATH}))
    client.call(
        "type_define",
        {"kind": "node", "name": "keeper", "fields": [{"name": "display", "value": "text"}]},
    )
    applied(
        client.call(
            "graph_write",
            {
                "nodes": [
                    {
                        "type": "keeper",
                        "key": NODE_KEY,
                        "fields": [{"name": "display", "type": "text", "value": FIELD_VALUE}],
                    }
                ],
                "edges": [],
            },
        )
    )


def records(data_root: pathlib.Path, env: dict[str, str]) -> list[dict]:
    """`engramd records` for tenant-a: one opened record per line."""
    full = os.environ.copy()
    full.update(
        {
            "ENGRAM_DATA_ROOT": str(data_root),
            "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
            **env,
        }
    )
    ran = subprocess.run(
        [str(BINARY), "records", "--tenant", "tenant-a"],
        capture_output=True,
        text=True,
        env=full,
        check=False,
        timeout=60,
    )
    assert ran.returncode == 0, ran.stderr
    return [json.loads(line) for line in ran.stdout.splitlines()]


def test_the_log_keeps_no_content_and_records_prints_it_opened(tmp_path):
    """C5: no content in the log, format 5, checksums without a key, and
    `engramd records` gives the content back."""
    build_binary()
    data_root = tmp_path / "data"
    daemon = Daemon(data_root)
    env = {name: value for name, value in os.environ.items() if name == "ENGRAM_COMPOSITION"}
    composition = data_root.parent / f"{data_root.name}.composition.json"
    if composition.exists():
        env["ENGRAM_COMPOSITION"] = str(composition)
    try:
        write_everything(Mcp(daemon.address))
    finally:
        daemon.stop()

    lines = log_bytes(data_root)
    assert len(lines) >= 6, f"a record per write: {len(lines)}"
    for line in lines:
        header, text = split_log_line(line.decode())
        assert header["format"] == 5, header
        digest = "sha256:" + hashlib.sha256(text.encode()).hexdigest()
        assert header["checksum"] == digest, "the checksum holds without a key"
    held = b"\n".join(lines)
    for text in CONTENT:
        for spelled in spellings(text):
            assert spelled not in held, f"the log holds {text!r} as {spelled[:24]!r}"

    opened = records(data_root, env)
    assert [entry["position"] for entry in opened] == list(range(1, len(lines) + 1))
    assert all(entry["format"] == 5 for entry in opened)
    printed = json.dumps(opened, ensure_ascii=False)
    for text in CONTENT:
        assert text in printed, f"records prints {text!r} opened"
    first = opened[0]["record"]
    assert first["batch"][0]["target"]["path"] == FIRST_PATH
    assert first["attribution"][0]["intent"] == INTENT
    assert first["effects"][0]["value"]["body"] == BODY


def test_an_import_carries_sealed_records_and_their_keys_without_the_master_key(tmp_path):
    """C5: `engramd import` checks and carries sealed records without a key.

    What was written on the file composition is imported into SQLite with
    the master key file moved away: every record passes the checks that take
    no key, and the wrapped keys go across as they are. With the key file
    back, the daemon on SQLite reads what was written.
    """
    build_binary()
    data = tmp_path / "data"
    files = tmp_path / "files.composition.json"
    files.write_text(json.dumps(processes.FILE_COMPOSITION), encoding="utf-8")
    first = Daemon(data, {"ENGRAM_COMPOSITION": str(files)})
    try:
        client = Mcp(first.address)
        write_everything(client)
        written = client.call("text_read", {"path": MOVED_PATH})["item"]["body"]
    finally:
        first.stop()

    key_file = data.parent / f"{data.name}.keys"
    away = tmp_path / "away.keys"
    key_file.rename(away)
    sqlite = composition_env(data, "sqlite")
    code, out, err = processes.engramd_once(data, sqlite, "import")
    assert code == 0, err
    assert "keys carried" in out, out
    assert not key_file.exists(), "the import made no master key"

    away.rename(key_file)
    second = Daemon(data, sqlite)
    try:
        read = Mcp(second.address).call("text_read", {"path": MOVED_PATH})
        assert read["item"]["body"] == written, read
    finally:
        second.stop()


def test_records_reads_a_log_that_is_being_written(tmp_path):
    """C5: `engramd records` run again and again while the daemon writes.

    Each run exits cleanly, every line it prints parses, the positions run
    from 1 without a gap, and each record's checksum was checked as it was
    opened: a record caught half written would fail one of these.
    """
    build_binary()
    data_root = tmp_path / "data"
    daemon = Daemon(data_root)
    env = {name: value for name, value in os.environ.items() if name == "ENGRAM_COMPOSITION"}
    composition = data_root.parent / f"{data_root.name}.composition.json"
    if composition.exists():
        env["ENGRAM_COMPOSITION"] = str(composition)
    done = threading.Event()
    failures: list[object] = []

    def keep_writing() -> None:
        client = Mcp(daemon.address)
        try:
            applied(client.call("text_write", {"path": "notes/stream.md", "body": BODY}))
            addition = {"path": "notes/stream.md", "addition": " " + ADDITION}
            while not done.is_set():
                applied(client.call("text_append", addition))
        except Exception as error:  # reported by the main thread
            failures.append(error)

    writer = threading.Thread(target=keep_writing)
    writer.start()
    seen = []
    try:
        for _ in range(12):
            opened = records(data_root, env)
            positions = [entry["position"] for entry in opened]
            assert positions == list(range(1, len(positions) + 1)), positions
            assert all(entry["format"] == 5 and entry["checksum"] for entry in opened)
            seen.append(len(opened))
    finally:
        done.set()
        writer.join(timeout=60)
        daemon.stop()
    assert not failures, failures
    assert seen[-1] > seen[0], f"the log grew while it was read: {seen}"
