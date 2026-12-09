"""Unit tests for the rule that an adapter runs the suite of each role it takes."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "check_conformance",
    Path(__file__).resolve().parents[2] / "scripts" / "check_conformance.py",
)
assert SPEC and SPEC.loader
check_conformance = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = check_conformance
SPEC.loader.exec_module(check_conformance)

ADAPTER = """
#[async_trait]
impl LogStore for DiskLog {
}
impl StateStore for DiskState {}
"""


def crate(root: Path, name: str, source: str, test: str) -> None:
    (root / name / "src").mkdir(parents=True)
    (root / name / "tests").mkdir()
    (root / name / "src" / "lib.rs").write_text(source, encoding="utf-8")
    (root / name / "tests" / "ports.rs").write_text(test, encoding="utf-8")


def uncovered(root: Path) -> list[tuple[str, str]]:
    return [
        (name, port) for name, port, _, covered in check_conformance.findings(root) if not covered
    ]


def test_an_adapter_that_runs_every_suite_of_its_roles_passes(tmp_path: Path) -> None:
    crate(
        tmp_path,
        "store-disk",
        ADAPTER,
        "engram_conformance::log_port!(tests; fresh());\n"
        "mod state { engram_conformance::state_port! ( tests ; fresh()); }\n",
    )
    found = check_conformance.findings(tmp_path)
    assert [(name, port, types) for name, port, types, _ in found] == [
        ("store-disk", "LogStore", ["DiskLog"]),
        ("store-disk", "StateStore", ["DiskState"]),
    ]
    assert uncovered(tmp_path) == []


def test_a_role_whose_suite_is_not_run_is_reported(tmp_path: Path) -> None:
    crate(tmp_path, "store-disk", ADAPTER, "engram_conformance::log_port!(tests; fresh());\n")
    assert uncovered(tmp_path) == [("store-disk", "StateStore")]


def test_a_suite_named_only_in_a_comment_does_not_count(tmp_path: Path) -> None:
    crate(
        tmp_path,
        "store-disk",
        ADAPTER,
        "engram_conformance::log_port!(tests; fresh());\n"
        "// engram_conformance::state_port!(tests; fresh());\n",
    )
    assert uncovered(tmp_path) == [("store-disk", "StateStore")]


def test_asking_only_which_cases_fail_is_not_running_the_suite(tmp_path: Path) -> None:
    crate(
        tmp_path,
        "store-disk",
        ADAPTER,
        "engram_conformance::log_port!(tests; fresh());\n"
        "let failed = engram_conformance::state_port!(failures; broken());\n",
    )
    assert uncovered(tmp_path) == [("store-disk", "StateStore")]


def test_a_crate_that_takes_no_role_owes_nothing(tmp_path: Path) -> None:
    crate(tmp_path, "data", "pub trait LogStore {}\n// impl LogStore for Nothing {}\n", "")
    assert check_conformance.findings(tmp_path) == []
