"""End-to-end tests for several processes on one data root.

Property guarded (S-4): at any moment at most one writer writes a position
of a tenant's log. Every test starts real daemons on a real SQLite file,
which is the composition processes can share, or on the file composition,
which is one process's. The scenarios live in `processes.py`; the tests here
say what must be true of what the scenarios saw.

The lease is shortened to two seconds so a takeover takes seconds. The
acceptance script runs the same scenarios on the daemon's own default.
"""

from __future__ import annotations

import json
import shutil

import processes
import pytest
from support import (
    FIXTURES,
    OLD_DIRECTORIES,
    Daemon,
    build_binary,
    composition_env,
    log_digests,
    replay_recorded_reads,
)

LEASE_SECONDS = 2
NOT_WRITER = "not_servable/not_writer"


def test_a_second_process_reads_and_refuses_writes(tmp_path):
    """C11: on a shared composition the second process serves reads only.

    It reads what the first wrote before and after it started, refuses a
    write as `not_writer` however long it waits while the first is alive,
    and nothing of it is in the log. A second process that writes, or a
    writer that loses the tenant by being idle, turns this red.
    """
    build_binary()
    facts = processes.a_second_process_serves_reads_only(tmp_path, LEASE_SECONDS)
    assert facts["first_is_writer"] is True
    assert facts["second_is_writer"] is False
    assert facts["second_reads"]["outcome"] == "served"
    assert facts["second_reads"]["item"]["body"] == "written by the first process"
    assert facts["second_lists"] == ["notes/a.md"]
    assert facts["second_write"] == NOT_WRITER
    assert facts["later_write"] == "applied"
    assert facts["second_reads_later"]["item"]["body"] == "written again"
    assert facts["second_keyword_status"] == "ready"
    assert facts["second_keyword"] == facts["first_keyword"] == "1 hit(s), ready"
    assert facts["second_write_after_a_lease"] == NOT_WRITER
    assert facts["first_still_writer"] is True
    assert facts["positions"] == [1, 2]


def test_a_killed_writer_is_taken_over_by_the_other_process(tmp_path):
    """C11: within a lease and a renewal interval the other process writes.

    Nobody asks it to: it says it is the writer before any write reaches it.
    Its first write follows the dead writer's last, and the keyword index,
    which was the dead process's, serves again. Waiting for a write before
    taking over, or starting a second history, turns this red.
    """
    build_binary()
    facts = processes.the_other_process_takes_over(tmp_path, LEASE_SECONDS)
    assert facts["write_before_the_kill"] == NOT_WRITER
    assert facts["seconds_until_writer"] is not None, "it never took over unasked"
    assert facts["seconds_until_writer"] <= facts["bound"], facts
    assert facts["write_after"] == "applied"
    assert facts["position_after"] == 2
    assert facts["reads_the_first_writers"] == "served"
    assert facts["positions"] == [1, 2]
    assert facts["keyword_search_refused"] is False, facts
    assert facts["keyword_hits"] == 1


def test_a_writer_stopped_past_its_lease_is_refused_when_it_resumes(tmp_path):
    """C11: a writer stopped by a real signal for longer than its lease.

    The other process takes over and writes. The old writer, let go on, gets
    `not_writer` for its next write and the one after, says it is not the
    writer, and the log holds nothing of it from after the pause. Letting
    the resumed writer write, or handing it the tenant back, turns this red.
    """
    build_binary()
    facts = processes.a_stopped_writer_is_refused_when_it_resumes(tmp_path, LEASE_SECONDS)
    assert facts["seconds_until_writer"] is not None, "nobody took over"
    assert facts["seconds_until_writer"] <= facts["bound"], facts
    assert facts["write_meanwhile"] == "applied"
    assert facts["write_meanwhile_warnings"] == [], "the new writer's index kept up"
    assert facts["keyword_on_new"] == "1 hit(s), ready"
    assert facts["keyword_on_old"] == "1 hit(s), ready", "the old process still reads"
    assert facts["resumed_write"] == NOT_WRITER
    assert facts["resumed_write_again"] == NOT_WRITER
    assert facts["old_is_writer"] is False
    assert facts["new_is_writer"] is True
    assert facts["late_text_on_new"] == "not_found"
    assert facts["positions_after_resume"] == [1, 2]
    assert facts["next_write_position"] == 3


def test_a_commit_stalled_past_the_lease_does_not_land(tmp_path):
    """C11, S-4: the lease is checked in the append, not before it.

    The old writer has decided a batch and is held up before the append
    until another process has the tenant. The new writer has written
    nothing, so the head is where the stalled commit expects it. Let go, the
    stalled append is refused as `not_writer` and the log is as it was. An
    append that trusts a lease checked earlier turns this red.
    """
    build_binary()
    facts = processes.a_commit_stalled_past_the_lease_does_not_land(tmp_path, LEASE_SECONDS)
    assert facts["seconds_until_writer"] is not None, "nobody took over"
    assert facts["positions_before_release"] == [1]
    assert facts["stalled_write"] == NOT_WRITER
    assert facts["positions_after_release"] == [1]
    assert facts["stalled_text_on_new"] == "not_found"
    assert facts["next_write"] == "applied"
    assert facts["next_write_position"] == 2


def test_a_second_process_on_the_file_composition_does_not_serve(tmp_path):
    """C11: the file composition is served by one process, and a second says so.

    Its log and state are not visible to another process, so a second one
    would answer reads from a state that no longer follows the log. It exits
    non-zero before it listens, naming the tenant and why. A second process
    that serves stale reads turns this red.
    """
    build_binary()
    facts = processes.a_second_process_on_files_does_not_serve(tmp_path)
    assert facts["second_exit"] not in (0, None), facts
    assert facts["second_listened"] is False
    assert "tenant-a" in facts["second_said"], facts["second_said"]
    assert "another process" in facts["second_said"]
    assert facts["first_goes_on"] == "applied"


@pytest.mark.parametrize("name", OLD_DIRECTORIES)
def test_an_old_data_directory_is_imported_and_reads_back_as_recorded(tmp_path, name):
    """C13, S-9: an old directory, imported into SQLite, answers as recorded.

    The import is asked for by name; it copies the records as they are and
    leaves the files alone. Every read the earlier program answered is then
    answered the same from the database. An import that re-seals, renumbers
    or drops a record turns this red, by the first read that differs.
    """
    build_binary()
    fixture = FIXTURES / name
    data = tmp_path / "data"
    shutil.copytree(fixture / "data", data)
    recorded = json.loads((fixture / "digests.json").read_text())["log_sha256"]
    reads = json.loads((fixture / "reads.json").read_text())
    env = composition_env(data, "sqlite")

    code, out, err = processes.engramd_once(data, env, "import")
    assert code == 0, err
    lines = sum(
        len((tenant / "log.jsonl").read_text().splitlines())
        for tenant in data.iterdir()
        if (tenant / "log.jsonl").exists()
    )
    imported = sum(
        len(processes.stored_positions(data, "sqlite", tenant))
        for tenant in ("tenant-a", "tenant-b")
    )
    assert imported == lines, out

    server = Daemon(data, extra_env=env)
    try:
        assert replay_recorded_reads(server.address, reads) == []
    finally:
        server.stop()
    assert log_digests(data) == recorded, "the import or the reads changed a log file"

    # Asked again, the import finds everything there and adds nothing.
    code, out, err = processes.engramd_once(data, env, "import")
    assert code == 0, err
    assert "imported 0 records" in out, out


def test_an_import_with_nowhere_to_go_is_refused(tmp_path):
    """C13: importing into the file composition the files already are is refused by name."""
    build_binary()
    file = tmp_path.parent / f"{tmp_path.name}.files.json"
    file.write_text(json.dumps(processes.FILE_COMPOSITION), encoding="utf-8")
    code, _, err = processes.engramd_once(tmp_path, {"ENGRAM_COMPOSITION": str(file)}, "import")
    assert code not in (0, None)
    assert "nothing to import" in err, err


@pytest.mark.parametrize("value", ["0", "soon", "-3", "1.5"])
def test_a_lease_length_that_is_not_whole_seconds_stops_the_process(tmp_path, value):
    """A lease the process cannot keep is refused at the start, naming the setting."""
    build_binary()
    code, out, err = processes.engramd_once(tmp_path, {"ENGRAM_LEASE_SECONDS": value})
    assert code not in (0, None), out
    assert "LISTENING" not in out
    assert "ENGRAM_LEASE_SECONDS" in err, err
