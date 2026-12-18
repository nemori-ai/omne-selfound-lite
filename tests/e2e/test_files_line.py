"""End-to-end tests for the texts kept as files.

Property guarded: `files/` under a tenant's directory is a copy of the
texts that a person can open, folded from the log. The system never reads
from it: a file changed by hand changes no answer, is reported by a check
that is asked for by name, and is put back by a rebuild that is asked for
by name. A path that cannot safely be a file name is not written, and is
listed.

The copy is the file backend's, kept where it holds the log, so most of
these tests are about that backend's files and are skipped on any other
composition.
"""

from __future__ import annotations

import json
import pathlib
import shutil

import processes
import pytest
from support import Daemon, Mcp, build_binary, composition_env

FILE_ENV = {"ENGRAM_KEYWORD_INDEX": "off"}


def files_of(root: pathlib.Path, tenant: str = "tenant-a") -> dict[str, str]:
    """Every file of a tenant's copy, by its path, with its text."""
    base = root / tenant / "files"
    return {
        str(file.relative_to(base)): file.read_text(encoding="utf-8")
        for file in sorted(base.rglob("*"))
        if file.is_file()
    }


def skipped_of(root: pathlib.Path, tenant: str = "tenant-a") -> list[dict]:
    listed = root / tenant / "files.skipped.json"
    return json.loads(listed.read_text()) if listed.exists() else []


def write(client: Mcp, path: str, body: str) -> dict:
    written = client.call("text_write", {"path": path, "body": body})
    assert written["outcome"] == "applied", written
    return written


@pytest.mark.data_files
def test_a_text_is_a_file_at_its_path_and_follows_the_item(tmp_path):
    """C14: what is written can be opened at the same path, and stays true.

    The file holds the body byte for byte, in any script; a rewrite, a move
    and a delete are followed; media is not copied; another tenant's texts
    are in its own directory. A copy written once and then left turns this
    red.
    """
    build_binary()
    server = Daemon(tmp_path, FILE_ENV)
    try:
        client = Mcp(server.address)
        first = write(client, "notes/plan.md", "Repaint the east wall.\n")
        write(client, "笔记/会议.md", "上线推迟到周四。\n")
        write(client, "notes/draft.md", "to be moved")
        write(client, "notes/scrap.md", "to be deleted")
        assert files_of(tmp_path) == {
            "notes/draft.md": "to be moved",
            "notes/plan.md": "Repaint the east wall.\n",
            "notes/scrap.md": "to be deleted",
            "笔记/会议.md": "上线推迟到周四。\n",
        }
        client.call(
            "text_write",
            {
                "path": "notes/plan.md",
                "body": "Repaint both walls.\n",
                "based_on": first["receipt"]["version"],
            },
        )
        client.call("item_move", {"from": "notes/draft.md", "to": "archive/2026/draft.md"})
        client.call("item_delete", {"path": "notes/scrap.md"})
        Mcp(server.address, "token-b").call("text_write", {"path": "b.md", "body": "tenant b's"})
        assert files_of(tmp_path) == {
            "archive/2026/draft.md": "to be moved",
            "notes/plan.md": "Repaint both walls.\n",
            "笔记/会议.md": "上线推迟到周四。\n",
        }
        assert files_of(tmp_path, "tenant-b") == {"b.md": "tenant b's"}
        assert skipped_of(tmp_path) == []
    finally:
        server.stop()


@pytest.mark.data_files
def test_a_path_that_cannot_be_a_file_name_is_listed_and_still_read(tmp_path):
    """C14: such an item is not written to disk, is listed, and reads as ever.

    A path with a `..` component, an absolute one and one with an empty
    component are each committed and read back through the tools; none has
    a file, inside the copy or anywhere above it; each is in the list with
    its reason. Joining the path to the directory as it comes turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, FILE_ENV)
    try:
        client = Mcp(server.address)
        unsafe = {
            "../../outside.md": "parent_component",
            "/tmp/engram-files-line.md": "absolute",
            "notes//double.md": "empty_component",
        }
        for path in unsafe:
            write(client, path, f"the text at {path}")
        write(client, "notes/fine.md", "an ordinary one")
        assert files_of(tmp_path) == {"notes/fine.md": "an ordinary one"}
        listed = {entry["path"]: entry["reason"] for entry in skipped_of(tmp_path)}
        assert listed == unsafe
        for path in unsafe:
            read = client.call("text_read", {"path": path})
            assert read["outcome"] == "served"
            assert read["item"]["body"] == f"the text at {path}"
        assert not (tmp_path.parent / "outside.md").exists()
        assert not (tmp_path.parent.parent / "outside.md").exists()
        assert not pathlib.Path("/tmp/engram-files-line.md").exists()
    finally:
        server.stop()


@pytest.mark.data_files
def test_a_copy_that_was_removed_is_built_again_by_name(tmp_path):
    """C14: the copy can be thrown away; `rebuild-files` folds it from the log."""
    build_binary()
    server = Daemon(tmp_path, FILE_ENV)
    try:
        client = Mcp(server.address)
        write(client, "notes/a.md", "alpha")
        write(client, "notes/b.md", "bravo")
        client.call("item_move", {"from": "notes/b.md", "to": "kept/b.md"})
        write(client, "../unsafe.md", "listed, not written")
        before = files_of(tmp_path)
        assert before == {"kept/b.md": "bravo", "notes/a.md": "alpha"}

        # Asked for while the tenant is being served, it is refused by name.
        code, _, err = processes.engramd_once(tmp_path, FILE_ENV, "rebuild-files")
        assert code not in (0, None)
        assert "tenant-a is being served" in err, err
    finally:
        server.stop()

    shutil.rmtree(tmp_path / "tenant-a" / "files")
    shutil.rmtree(tmp_path / "tenant-a" / "files.meta")
    code, out, err = processes.engramd_once(tmp_path, FILE_ENV, "rebuild-files")
    assert code == 0, err
    assert "tenant-a files rebuilt through 4" in out, out
    assert "skipped ../unsafe.md: the path has a `..` component" in out, out
    assert files_of(tmp_path) == before
    code, out, err = processes.engramd_once(tmp_path, FILE_ENV, "check-files")
    assert code == 0, (out, err)
    assert "tenant-a files through 4: 0 changed, 0 missing, 0 unexpected" in out


@pytest.mark.data_files
def test_a_file_edited_by_hand_is_reported_and_changes_no_answer(tmp_path):
    """C14: the system does not read from the copy, and says when it differs.

    A file is edited, one is removed and one is added by hand. Every read
    through the tools answers as before, on the running process and after a
    restart; the item's next write does not replace the edited file;
    `check-files` exits non-zero naming each of the three; `rebuild-files`
    puts the log's text back, after which the check is clean. Reading the
    file, or mending it without being asked, turns this red.
    """
    build_binary()
    server = Daemon(tmp_path, FILE_ENV)
    try:
        client = Mcp(server.address)
        first = write(client, "notes/a.md", "alpha as committed")
        write(client, "notes/b.md", "bravo as committed")
        copy = tmp_path / "tenant-a" / "files"
        (copy / "notes" / "a.md").write_text("alpha, edited by hand")
        (copy / "notes" / "b.md").unlink()
        (copy / "notes" / "extra.txt").write_text("put here by hand")

        read = client.call("text_read", {"path": "notes/a.md"})
        assert read["item"]["body"] == "alpha as committed"
        assert client.call("text_read", {"path": "notes/b.md"})["item"]["body"] == (
            "bravo as committed"
        )
        found = client.call("search", {"query": "edited", "mode": "literal"})
        assert found["total"] == 0, "the hand edit is nowhere in the answers"
        listed = [item["path"] for item in client.call("item_list", {"prefix": ""})["items"]]
        assert listed == ["notes/a.md", "notes/b.md"]

        client.call(
            "text_write",
            {
                "path": "notes/a.md",
                "body": "alpha, second version",
                "based_on": first["receipt"]["version"],
            },
        )
        assert (copy / "notes" / "a.md").read_text() == "alpha, edited by hand"
        assert [entry["reason"] for entry in skipped_of(tmp_path)] == ["changed_outside"]
    finally:
        server.stop()

    server = Daemon(tmp_path, FILE_ENV)
    try:
        read = Mcp(server.address).call("text_read", {"path": "notes/a.md"})
        assert read["item"]["body"] == "alpha, second version"
    finally:
        server.stop()
    assert (copy / "notes" / "a.md").read_text() == "alpha, edited by hand"

    code, out, err = processes.engramd_once(tmp_path, FILE_ENV, "check-files")
    assert code not in (0, None), out
    assert "tenant-a files through 3: 1 changed, 1 missing, 1 unexpected" in out, out
    for line in ("changed notes/a.md", "missing notes/b.md", "unexpected notes/extra.txt"):
        assert line in out, out
    assert "3 file(s) differ from the log" in err, err
    assert (copy / "notes" / "a.md").read_text() == "alpha, edited by hand", "a check mends nothing"

    code, out, err = processes.engramd_once(tmp_path, FILE_ENV, "rebuild-files")
    assert code == 0, err
    assert files_of(tmp_path) == {
        "notes/a.md": "alpha, second version",
        "notes/b.md": "bravo as committed",
    }
    assert skipped_of(tmp_path) == []
    code, out, err = processes.engramd_once(tmp_path, FILE_ENV, "check-files")
    assert code == 0, (out, err)


def test_where_the_log_is_not_in_files_there_is_no_copy_and_the_commands_say_so(tmp_path):
    """C14: the copy is the file backend's, kept where it holds the log.

    On the SQLite composition nothing is written under `files/`, and both
    subcommands refuse by name instead of reporting an empty copy as clean.
    """
    build_binary()
    env = composition_env(tmp_path, "sqlite")
    server = Daemon(tmp_path, env)
    try:
        write(Mcp(server.address), "notes/a.md", "alpha")
    finally:
        server.stop()
    assert not (tmp_path / "tenant-a" / "files").exists()
    for command in ("check-files", "rebuild-files"):
        code, out, err = processes.engramd_once(tmp_path, env, command)
        assert code not in (0, None), out
        assert "only where the file backend holds the log" in err, err


@pytest.mark.data_files
def test_a_log_that_cannot_be_opened_is_not_reported_as_a_tenant_in_use(tmp_path):
    """C14: when the lease cannot be taken because the log is damaged, the
    command says so; it does not tell the operator to stop a process that
    is not running."""
    build_binary()
    server = Daemon(tmp_path, FILE_ENV)
    try:
        client = Mcp(server.address)
        write(client, "notes/a.md", "alpha")
        write(client, "notes/b.md", "bravo")
    finally:
        server.stop()
    log = tmp_path / "tenant-a" / "log.jsonl"
    first, second = log.read_text(encoding="utf-8").splitlines()
    # One changed character inside the first record: damage before the tail.
    damaged = first.replace('"domain":"default"', '"domain":"defaulT"', 1)
    assert damaged != first
    log.write_text(damaged + "\n" + second + "\n", encoding="utf-8")
    for command in ("check-files", "rebuild-files"):
        code, _, err = processes.engramd_once(tmp_path, FILE_ENV, command)
        assert code not in (0, None), command
        assert "cannot take the lease of tenant tenant-a" in err, err
        assert "is being served" not in err, err
