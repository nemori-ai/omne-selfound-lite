"""End-to-end tests for the storage line: ports, backends and what survives them.

Every test drives the real daemon over HTTP on real files. The expected
values of the data-directory tests were recorded by the programs of earlier
runs and are checked in next to the directories those programs wrote; none
of them comes from this program's own output.
"""

from __future__ import annotations

import json
import shutil

import pytest
from support import (
    FIXTURES,
    OLD_DIRECTORIES,
    Daemon,
    build_binary,
    log_digests,
    replay_recorded_reads,
)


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
