"""End-to-end tests for the storage line: ports, backends and what survives them.

Every test drives the real daemon over HTTP on real files. The expected
values of the data-directory tests were recorded by the programs of earlier
runs and are checked in next to the directories those programs wrote; none
of them comes from this program's own output.
"""

from __future__ import annotations

import hashlib
import json
import re
import shutil

import pytest
from support import REPO, Daemon, Mcp, build_binary

FIXTURES = REPO / "tests" / "e2e" / "fixtures"
# Data directories written by earlier programs, each with the reads its
# writer's successor answered on it (`reads.json`) and its logs' digests.
OLD_DIRECTORIES = ["third-slice-data", "fifth-slice-data"]

CONTENT_BASE = re.compile(r"http://127\.0\.0\.1:\d+")


def without_address(reply: dict) -> dict:
    """A reply with the daemon's own address taken out: the port is new on every start."""
    return json.loads(CONTENT_BASE.sub("http://daemon", json.dumps(reply)))


def log_digests(data) -> dict[str, str]:
    return {
        tenant.name: hashlib.sha256((tenant / "log.jsonl").read_bytes()).hexdigest()
        for tenant in sorted(data.iterdir())
        if (tenant / "log.jsonl").exists()
    }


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
        clients: dict[str, Mcp] = {}
        for read in reads:
            token = read["token"]
            client = clients.setdefault(token, Mcp(server.address, token))
            is_error, reply = client.call_raw(read["tool"], read["arguments"])
            assert is_error == read["is_error"], (read["tool"], read["arguments"], reply)
            assert without_address(reply) == without_address(read["reply"]), (
                read["tool"],
                read["arguments"],
            )
    finally:
        server.stop()
    assert log_digests(data) == recorded, "serving reads changed a log"

    # A second start, now from whatever checkpoint the first one left.
    server = Daemon(data)
    try:
        client = Mcp(server.address, reads[0]["token"])
        is_error, reply = client.call_raw(reads[0]["tool"], reads[0]["arguments"])
        assert not is_error
        assert without_address(reply) == without_address(reads[0]["reply"])
    finally:
        server.stop()
    assert log_digests(data) == recorded, "a restart changed a log"
