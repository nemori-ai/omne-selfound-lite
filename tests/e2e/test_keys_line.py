"""The key role and the master key, through the real daemon.

C3 and C4 of the eleventh run. The master key lives in a file beside the
data root, never in it. A first start makes it, owner-only, and the
tenant's key is made in the key role under it. A start that finds keys and
no key file refuses by name and makes nothing; a key file that cannot be
read refuses by name and is left as it is; several processes starting at
once share one file. A composition that names no key role does not start.
No secret reaches the process's output.
"""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import threading

from support import BINARY, TOKENS, Daemon, Mcp, build_binary, composition_env


def key_file(data_root: pathlib.Path) -> pathlib.Path:
    """Where a data root's master key file goes when nothing names it."""
    return data_root.parent / f"{data_root.name}.keys"


def run(data_root: pathlib.Path, *arguments: str, env: dict[str, str] | None = None):
    """One run of the daemon to its end: its exit code and both outputs."""
    full = os.environ.copy()
    full.update(
        {
            "ENGRAM_DATA_ROOT": str(data_root),
            "ENGRAM_BIND": "127.0.0.1:0",
            "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        }
    )
    full.update(env or {})
    return subprocess.run(
        [str(BINARY), *arguments], capture_output=True, text=True, env=full, check=False, timeout=60
    )


def secrets(path: pathlib.Path) -> list[str]:
    """The secrets a key file holds, as hex."""
    return [entry["secret"] for entry in json.loads(path.read_text())["keys"]]


def started_and_stopped(data_root: pathlib.Path, env: dict[str, str]) -> str:
    """Start the daemon, write once, stop it; everything it printed."""
    daemon = Daemon(data_root, env)
    try:
        Mcp(daemon.address).call("text_write", {"path": "a.md", "body": "a first note"})
    finally:
        daemon.stop()
    out = daemon.process.stdout.read() if daemon.process.stdout else ""
    err = daemon.process.stderr.read() if daemon.process.stderr else ""
    return out + err


def test_a_first_start_generates_the_master_key_beside_the_data_root(tmp_path):
    """C4: the first start makes one owner-only key file beside the data root.

    The file is not inside the data root, the process prints none of its
    secrets, and the tenant's key is in the key role under that master key.
    """
    build_binary()
    data_root = tmp_path / "data"
    env = composition_env(data_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    printed = started_and_stopped(data_root, env)
    file = key_file(data_root)
    assert file.is_file(), "the key file is beside the data root"
    assert oct(file.stat().st_mode & 0o777) == oct(0o600), "owner only"
    inside = [path for path in data_root.rglob("*.keys")]
    assert inside == [], f"no key file inside the data root: {inside}"
    held = json.loads(file.read_text())
    assert len(held["keys"]) == 1 and held["current"] == held["keys"][0]["id"]
    for secret in secrets(file):
        assert secret not in printed, "the process printed a master key"

    status = run(data_root, "keys", "status", env=env)
    assert status.returncode == 0, status.stderr
    assert f"master key {held['current']} current" in status.stdout, status.stdout
    assert f"live keys 1 under {held['current']}" in status.stdout, status.stdout
    for secret in secrets(file):
        assert secret not in status.stdout + status.stderr, "status printed a master key"


def test_keys_without_the_key_file_refuse_to_start(tmp_path):
    """C4: keys in the key role and no key file: MasterKeyMissing, nothing made."""
    build_binary()
    data_root = tmp_path / "data"
    env = composition_env(data_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    started_and_stopped(data_root, env)
    file = key_file(data_root)
    moved = tmp_path / "moved-away.keys"
    file.rename(moved)

    ran = run(data_root, env=env)
    assert ran.returncode != 0, ran.stdout
    assert "LISTENING" not in ran.stdout
    assert "MasterKeyMissing" in ran.stderr, ran.stderr
    assert not file.exists(), "no new master key was generated"

    # Put back, it serves again: the key it holds unwraps the tenant's key.
    moved.rename(file)
    started_and_stopped(data_root, env)


def test_a_key_file_without_the_master_that_wraps_the_keys_refuses_to_start(tmp_path):
    """C4: a key file that holds another master key is MasterKeyMissing too."""
    build_binary()
    first_root = tmp_path / "first"
    other_root = tmp_path / "other"
    env_first = composition_env(first_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    env_other = composition_env(other_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    started_and_stopped(first_root, env_first)
    started_and_stopped(other_root, env_other)
    # The first data root, started with the other root's master key.
    swapped = {**env_first, "ENGRAM_MASTER_KEYS": str(key_file(other_root))}
    ran = run(first_root, env=swapped)
    assert ran.returncode != 0, ran.stdout
    assert "MasterKeyMissing" in ran.stderr, ran.stderr


def test_an_unreadable_key_file_refuses_to_start_and_is_kept(tmp_path):
    """C4: a key file that cannot be read is named, and never written over."""
    build_binary()
    data_root = tmp_path / "data"
    env = composition_env(data_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    file = key_file(data_root)
    file.write_text("this is not a key file")
    ran = run(data_root, env=env)
    assert ran.returncode != 0, ran.stdout
    assert "master key file" in ran.stderr and "left as it is" in ran.stderr, ran.stderr
    assert file.read_text() == "this is not a key file", "the file was not touched"


def test_a_key_file_inside_the_data_root_is_refused(tmp_path):
    """I-55: the master key is never kept inside the data root."""
    build_binary()
    data_root = tmp_path / "data"
    env = composition_env(data_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    inside = data_root / "master.keys"
    ran = run(data_root, env={**env, "ENGRAM_MASTER_KEYS": str(inside)})
    assert ran.returncode != 0, ran.stdout
    assert "inside the data root" in ran.stderr, ran.stderr
    assert not inside.exists()


def test_two_first_starts_share_one_key_file(tmp_path):
    """C4: processes that start at once on a new data root make one key file.

    On a composition several processes may share, both serve; on the file
    composition the second says the tenant is served elsewhere. Either way
    there is one key file afterwards, and a later start unwraps the
    tenant's key with it.
    """
    build_binary()
    data_root = tmp_path / "data"
    env = composition_env(data_root, os.environ.get("ENGRAM_E2E_COMPOSITION", "file"))
    results: list[subprocess.CompletedProcess] = []

    def once() -> None:
        results.append(run(data_root, "keys", "status", env=env))

    # `keys status` never makes a key file; the race is between daemons.
    daemons: list[Daemon] = []
    errors: list[str] = []

    def start() -> None:
        try:
            daemons.append(Daemon(data_root, env))
        except RuntimeError as error:
            errors.append(str(error))

    threads = [threading.Thread(target=start) for _ in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    for daemon in daemons:
        daemon.stop()
    assert daemons, f"at least one daemon started: {errors}"
    for error in errors:
        assert "MasterKey" not in error and "master key" not in error, error
    files = sorted(path.name for path in tmp_path.iterdir() if path.name.endswith(".keys"))
    assert files == ["data.keys"], files
    leftovers = [path.name for path in tmp_path.iterdir() if path.name.endswith(".tmp")]
    assert leftovers == [], leftovers
    started_and_stopped(data_root, env)
    once()
    assert results[0].returncode == 0, results[0].stderr


def test_a_composition_without_a_key_role_does_not_start(tmp_path):
    """C3: a composition that names no key role is refused by name."""
    build_binary()
    data_root = tmp_path / "data"
    file = tmp_path / "no-keys.json"
    file.write_text(
        json.dumps(
            {
                "backends": [{"name": "files", "kind": "file"}],
                "roles": {"log": ["files"], "state": ["files"], "content": ["files"]},
            }
        )
    )
    ran = run(data_root, env={"ENGRAM_COMPOSITION": str(file)})
    assert ran.returncode != 0, ran.stdout
    assert "the composition is not valid" in ran.stderr and "keys role" in ran.stderr, ran.stderr
