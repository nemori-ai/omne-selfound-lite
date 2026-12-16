"""End-to-end tests for the storage line: ports, backends and what survives them.

Every test drives the real daemon over HTTP on real files. The expected
values of the data-directory tests were recorded by the programs of earlier
runs and are checked in next to the directories those programs wrote; none
of them comes from this program's own output.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import time

import pytest
from support import (
    BINARY,
    COMPOSITION,
    COMPOSITIONS,
    FIXTURES,
    OLD_DIRECTORIES,
    TOKENS,
    Daemon,
    Mcp,
    build_binary,
    composition_env,
    log_digests,
    replay_recorded_reads,
)


@pytest.mark.data_files
@pytest.mark.parametrize("name", OLD_DIRECTORIES)
def test_an_old_data_directory_reads_back_as_recorded(tmp_path, name):
    """C13, S-9: every recorded read answers the same and no log byte changes.

    Guards I-52: a log written by an earlier program is read as it is. A
    program that rewrote old lines, folded them differently or lost a version
    turns this red: by the digests, or by the first read that differs.
    """
    build_binary()
    fixture = FIXTURES / name
    data = tmp_path / "data"
    shutil.copytree(fixture / "data", data)
    recorded = json.loads((fixture / "digests.json").read_text())["log_sha256"]
    assert log_digests(data) == recorded, "the fixture itself is not what was recorded"
    reads = json.loads((fixture / "reads.json").read_text())
    assert len(reads) >= 50, "the recording is too thin to prove anything"

    server = Daemon(data)
    try:
        assert replay_recorded_reads(server.address, reads) == []
    finally:
        server.stop()
    assert log_digests(data) == recorded, "serving reads changed a log"

    # A second start, now from whatever checkpoint the first one left.
    server = Daemon(data)
    try:
        assert replay_recorded_reads(server.address, reads[:10]) == []
    finally:
        server.stop()
    assert log_digests(data) == recorded, "a restart changed a log"


def send_and_hang_up(address: str, session: str, arguments: dict, linger: float) -> None:
    """Send one `text_write` on a raw connection and close it without reading."""
    payload = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {"name": "text_write", "arguments": arguments},
        }
    ).encode()
    host, port = address.rsplit(":", 1)
    raw = socket.create_connection((host, int(port)))
    try:
        raw.sendall(
            (
                f"POST /mcp HTTP/1.1\r\nHost: {address}\r\n"
                "Content-Type: application/json\r\n"
                "Accept: application/json, text/event-stream\r\n"
                "Authorization: Bearer token-a\r\n"
                f"Mcp-Session-Id: {session}\r\n"
                "MCP-Protocol-Version: 2025-06-18\r\n"
                f"Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n"
            ).encode()
            + payload
        )
        time.sleep(linger)
    finally:
        raw.close()


@pytest.mark.parametrize(
    ("body", "linger"),
    [("sent, then the line dropped", 0.0), ("z" * 1_000_000, 0.03)],
    ids=["hang up at once", "hang up 30 ms into a 1 MB write"],
)
def test_a_request_that_hangs_up_leaves_no_half_commit(tmp_path, body, linger):
    """C8, S-5: a write whose client hangs up is committed whole or not at all.

    The client closes the connection without reading the answer, then asks
    again under the same operation id. A request the server took is on the
    books: the second ask is `replayed` with the receipt of the first. One
    that never arrived is simply `applied` now. Either way the item has one
    version and the log one record for it. A commit that stops half-way when
    its request is dropped, or one that runs twice, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        session = Mcp(server.address)

        def position() -> int:
            return session.call("describe", {})["position"]

        for round_number in range(1, 4):
            arguments = {
                "path": f"cut/{round_number}.md",
                "body": body,
                "operation_id": f"op-cut-{round_number}",
            }
            assert session.session is not None
            send_and_hang_up(server.address, session.session, arguments, linger)
            # Give a request that arrived the time to commit.
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and position() < round_number:
                time.sleep(0.02)
            arrived = position() == round_number

            again = Mcp(server.address).call("text_write", arguments)
            assert again["outcome"] == ("replayed" if arrived else "applied"), again
            assert again["receipt"]["position"] == round_number
            assert again["receipt"]["version"] == 1
            history = session.call("item_history", {"path": arguments["path"]})
            assert history["total"] == 1, history
            read = session.call("text_read", {"path": arguments["path"]})
            assert read["item"]["body"] == body
            assert position() == round_number, "one record for it, no more"
            # And once more: now it is certainly on the books.
            third = Mcp(server.address).call("text_write", arguments)
            assert third["outcome"] == "replayed", third
            assert third["receipt"] == again["receipt"]
    finally:
        server.stop()


# --- compositions: what the process is assembled from ---------------------------


def described(client: Mcp) -> dict:
    description = client.call("describe", {})
    assert description["outcome"] == "served", description
    return description


def providers(description: dict) -> dict[str, str | None]:
    return {path["name"]: path.get("provider") for path in description["access_paths"]}


def test_describe_names_the_backends_this_run_is_assembled_from(tmp_path):
    """C10: the composition, the writer and each path's provider are the plan's.

    The expectation is the composition this run started the daemon on, not
    anything the daemon said: the backend named for the log holds the log
    (its file is there), the paths read from current state name the state's
    backend, keyword search names the side-band, and a path nothing serves
    names nobody. A description that says `file` whatever it runs on turns
    this red on the SQLite composition.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "a.md", "body": "kingfisher"})
        description = described(client)
    finally:
        server.stop()

    given = COMPOSITIONS[COMPOSITION]
    expected = {
        "file": {
            "log": {"name": "files", "kind": "file"},
            "state": {"name": "files", "kind": "file"},
            "content": {"name": "files", "kind": "file"},
            "sidebands": [{"name": "keywords", "kind": "tantivy"}],
            "keys": {"name": "files", "kind": "file"},
        },
        "sqlite": {
            "log": {"name": "main", "kind": "sqlite"},
            "state": {"name": "main", "kind": "sqlite"},
            "content": {"name": "files", "kind": "file"},
            "sidebands": [{"name": "keywords", "kind": "tantivy"}],
            "keys": {"name": "main", "kind": "sqlite"},
        },
    }[COMPOSITION]
    assert description["composition"] == expected
    if given is not None:
        kinds = {entry["name"]: entry["kind"] for entry in given["backends"]}
        assert kinds[given["roles"]["log"][0]] == expected["log"]["kind"]
    assert description["writer"] is True
    assert description["limits"]["group_batches"] == 64

    state, log = expected["state"]["name"], expected["log"]["name"]
    assert providers(description) == {
        "by_path": state,
        "by_version": log,
        "history": state,
        "by_prefix": state,
        "literal_search": state,
        "keyword_search": "keywords",
        "semantic_search": None,
        "lineage": state,
        "media_range": "files",
        # The reads of structure answer from current state.
        "by_key": state,
        "by_type": state,
        "adjacency": state,
        "types": state,
        # The order of changes is read from the log; where a range is now,
        # from what current state keeps of each version.
        "changes": log,
        "range_location": state,
        # The grants in force are kept in current state.
        "grants": state,
        # So are the domains and the definition each one has.
        "domains": state,
        "model": state,
    }
    # The backend named for the log is where the log is.
    holds_log = {"file": tmp_path / "tenant-a" / "log.jsonl", "sqlite": tmp_path / "engram.db"}
    assert holds_log[expected["log"]["kind"]].exists()
    other = "sqlite" if expected["log"]["kind"] == "file" else "file"
    assert not holds_log[other].exists()


def test_what_describe_says_is_unsupported_is_refused(tmp_path):
    """C10: with the keyword index off, describe says so and a keyword search is refused.

    Both read the same plan, so they cannot disagree; literal search, which
    the state serves, still works.
    """
    build_binary()
    server = Daemon(tmp_path, {"ENGRAM_KEYWORD_INDEX": "off"})
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "a.md", "body": "kingfisher"})
        description = described(client)
        keyword = {path["name"]: path for path in description["access_paths"]}["keyword_search"]
        assert keyword["status"] == "unsupported"
        assert "provider" not in keyword
        assert description["composition"]["sidebands"] == []
        is_error, refused = client.call_raw("search", {"query": "kingfisher"})
        assert is_error and refused["code"] == "unsupported", refused
        literal = client.call("search", {"query": "kingfisher", "mode": "literal"})
        assert literal["total"] == 1
    finally:
        server.stop()


def run_engramd(tmp_path, env: dict[str, str], *arguments: str) -> subprocess.CompletedProcess:
    full = os.environ.copy()
    full.update(
        {
            "ENGRAM_DATA_ROOT": str(tmp_path),
            "ENGRAM_BIND": "127.0.0.1:0",
            "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        }
    )
    full.update(env)
    return subprocess.run(
        [str(BINARY), *arguments], capture_output=True, text=True, env=full, check=False, timeout=30
    )


SQLITE = {"name": "main", "kind": "sqlite"}
FILES = {"name": "files", "kind": "file"}
WORDS = {"name": "words", "kind": "tantivy"}
INVALID = {
    "a backend of a kind no adapter is for": (
        {"backends": [SQLITE, {"name": "odd", "kind": "parquet"}], "roles": {}},
        ["`odd`", "`parquet`"],
    ),
    "a role naming a backend that is not listed": (
        {"backends": [SQLITE], "roles": {"log": ["main"], "state": ["nowhere"]}},
        ["state role", "`nowhere`"],
    ),
    "no log": (
        {"backends": [SQLITE], "roles": {"state": ["main"]}},
        ["log role", "exactly one"],
    ),
    "two logs": (
        {"backends": [SQLITE, FILES], "roles": {"log": ["main", "files"], "state": ["main"]}},
        ["log role", "main, files"],
    ),
    "no state": (
        {"backends": [SQLITE], "roles": {"log": ["main"]}},
        ["state role", "exactly one"],
    ),
    "two content authorities": (
        {
            "backends": [SQLITE, FILES, {"name": "more", "kind": "file"}],
            "roles": {"log": ["main"], "state": ["main"], "content": ["files", "more"]},
        },
        ["content role", "files, more"],
    ),
    "a role the backend does not take": (
        {
            "backends": [SQLITE, FILES],
            "roles": {"log": ["main"], "state": ["main"], "content": ["main"]},
        },
        ["`main`", "content role"],
    ),
    "a side-band role given to a store": (
        {
            "backends": [SQLITE, FILES],
            "roles": {"log": ["main"], "state": ["main"], "sideband": ["files"]},
        },
        ["`files`", "sideband role"],
    ),
    "two backends under one name": (
        {"backends": [SQLITE, {"name": "main", "kind": "file"}], "roles": {}},
        ["two backends", "`main`"],
    ),
}


@pytest.mark.parametrize("case", INVALID)
def test_an_invalid_composition_stops_the_process_and_names_the_rule(tmp_path, case):
    """C9, S-6: the process does not run on a composition that is not valid.

    Each case breaks one rule. The process exits non-zero before it listens,
    says which rule and which backend, and leaves the data root as it found
    it. Starting anyway on a guess turns this red.
    """
    build_binary()
    composition, named = INVALID[case]
    file = tmp_path.parent / f"{tmp_path.name}.invalid.json"
    file.write_text(json.dumps(composition), encoding="utf-8")
    ran = run_engramd(tmp_path, {"ENGRAM_COMPOSITION": str(file)})
    assert ran.returncode != 0, ran.stdout
    assert "LISTENING" not in ran.stdout
    assert "the composition is not valid" in ran.stderr, ran.stderr
    for part in named:
        assert part in ran.stderr, ran.stderr
    assert list(tmp_path.iterdir()) == [], "nothing was created on the way out"


def test_a_composition_file_that_is_missing_or_unreadable_stops_the_process(tmp_path):
    """C9: a named composition must be there and must parse; neither is guessed around."""
    build_binary()
    missing = run_engramd(tmp_path, {"ENGRAM_COMPOSITION": str(tmp_path / "none.json")})
    assert missing.returncode != 0
    assert "cannot read the composition" in missing.stderr, missing.stderr

    file = tmp_path.parent / f"{tmp_path.name}.misspelt.json"
    file.write_text(json.dumps({"backends": [FILES], "roles": {"logs": ["files"]}}))
    misspelt = run_engramd(tmp_path, {"ENGRAM_COMPOSITION": str(file)})
    assert misspelt.returncode != 0
    assert "does not parse" in misspelt.stderr and "logs" in misspelt.stderr, misspelt.stderr


def test_a_composition_without_a_content_role_refuses_media_by_name(tmp_path):
    """C9: no content role is a valid composition; media is refused, text is served."""
    build_binary()
    file = tmp_path.parent / f"{tmp_path.name}.no-content.json"
    file.write_text(
        json.dumps(
            {
                "backends": [SQLITE, WORDS],
                "roles": {"log": ["main"], "state": ["main"], "keys": ["main"]},
            }
        )
    )
    server = Daemon(tmp_path, {"ENGRAM_COMPOSITION": str(file)})
    try:
        client = Mcp(server.address)
        written = client.call("text_write", {"path": "a.md", "body": "text is served"})
        assert written["outcome"] == "applied"
        media = client.call(
            "media_write",
            {
                "path": "pictures/a.png",
                "digest": "sha256:" + "0" * 64,
                "size": 4,
                "media_type": "image/png",
            },
        )
        assert media["outcome"] == "rejected", media
        assert media["violations"][0]["code"] == "unsupported"
        description = described(client)
        assert "content" not in description["composition"]
        media_range = {p["name"]: p for p in description["access_paths"]}["media_range"]
        assert media_range["status"] == "unsupported" and "provider" not in media_range
    finally:
        server.stop()


def test_rebuild_index_rebuilds_the_index_the_composition_names(tmp_path):
    """The rebuild subcommand reads the same composition the daemon serves on.

    It folds the log the composition names, on whichever backend that is, so
    it reports one record and the next start finds the index ready.
    """
    build_binary()
    server = Daemon(tmp_path)
    try:
        Mcp(server.address).call("text_write", {"path": "a.md", "body": "alpha"})
    finally:
        server.stop()

    rebuilt = run_engramd(tmp_path, composition_env(tmp_path, COMPOSITION), "rebuild-index")
    assert rebuilt.returncode == 0, rebuilt.stderr
    assert "indexed through 1 of 1" in rebuilt.stdout, rebuilt.stdout

    server = Daemon(tmp_path)
    try:
        page = Mcp(server.address).call("search", {"query": "alpha"})
        assert page["total"] == 1
        assert page["coverage"]["readiness"] == "ready"
    finally:
        server.stop()


@pytest.mark.data_files
@pytest.mark.parametrize("written_by", ["this program", "an earlier release"])
def test_one_changed_byte_in_the_log_stops_the_start_and_names_the_record(tmp_path, written_by):
    """C23: a record whose bytes are not the ones that were written is damage,
    never content. One character of the second record is changed, in a log
    this program wrote and in one an earlier release wrote; the daemon does
    not start, and says which record it is. Put back, the same directory
    serves again.
    """
    build_binary()
    if written_by == "this program":
        first = Daemon(tmp_path)
        try:
            client = Mcp(first.address)
            for name in ("a", "b", "c"):
                client.call("text_write", {"path": f"notes/{name}.md", "body": f"body of {name}"})
        finally:
            first.stop()
        data, path = tmp_path, "notes/c.md"
    else:
        data = tmp_path / "data"
        shutil.copytree(FIXTURES / "third-slice-data" / "data", data)
        path = None

    log = data / "tenant-a" / "log.jsonl"
    intact = log.read_bytes()
    lines = intact.decode().splitlines()
    marker = '"initiated_by":"'
    at = lines[1].index(marker) + len(marker)
    lines[1] = lines[1][:at] + "x" + lines[1][at + 1 :]
    log.write_text("\n".join(lines) + "\n")
    assert len(log.read_bytes()) == len(intact), "one byte changed, none added"

    with pytest.raises(RuntimeError, match="log line 2 is corrupt"):
        Daemon(data)

    log.write_bytes(intact)
    again = Daemon(data)
    try:
        client = Mcp(again.address)
        if path is not None:
            assert client.call("text_read", {"path": path})["item"]["body"] == "body of c"
        assert client.call("item_list", {})["total"] >= 1
    finally:
        again.stop()
