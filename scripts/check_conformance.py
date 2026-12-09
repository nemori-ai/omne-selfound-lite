#!/usr/bin/env python3
"""Check that every storage adapter runs the conformance suite of each role it takes.

A storage port is a promise every backend makes the same way, and the suites
in rust/crates/engram-conformance are that promise written as cases. An
adapter that takes a role without running the role's suite makes the promise
unchecked. This check finds, in each crate under rust/crates, the roles its
sources implement (`impl <Port> for <Type>`) and requires the crate's own
tests to invoke that role's suite (`engram_conformance::<role>!(tests; ...)`).

One line per crate and role, PASS or FAIL.

Usage:
    python3 scripts/check_conformance.py

Exit code 0 when every role an adapter takes is covered, 1 otherwise.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "rust" / "crates"

# The port a source implements, and the suite its crate's tests must run.
SUITES = {
    "LogStore": "log_port",
    "StateStore": "state_port",
    "ContentStore": "content_port",
    "KeywordIndex": "keyword_port",
}
IMPLEMENTS = re.compile(r"\bimpl\s+(" + "|".join(SUITES) + r")\s+for\s+(\w+)")


def without_comments(source: str) -> str:
    """The source with line comments removed, so prose cannot stand in for code."""
    return "\n".join(line.split("//", 1)[0] for line in source.splitlines())


def roles_taken(crate: Path) -> dict[str, list[str]]:
    """Port name to the types of `crate` that implement it."""
    taken: dict[str, list[str]] = {}
    for source in sorted((crate / "src").rglob("*.rs")):
        code = without_comments(source.read_text(encoding="utf-8"))
        for port, implementer in IMPLEMENTS.findall(code):
            taken.setdefault(port, []).append(implementer)
    return taken


def suites_run(crate: Path) -> set[str]:
    """The suites the tests of `crate` invoke as tests."""
    run = set()
    for test in sorted((crate / "tests").rglob("*.rs")):
        code = without_comments(test.read_text(encoding="utf-8"))
        for suite in SUITES.values():
            if re.search(rf"\bengram_conformance::{suite}!\s*\(\s*tests\s*;", code):
                run.add(suite)
    return run


def findings(crates: Path) -> list[tuple[str, str, list[str], bool]]:
    """(crate, port, implementers, covered) for every role an adapter takes."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        run = suites_run(crate)
        for port, implementers in sorted(roles_taken(crate).items()):
            found.append((crate.name, port, implementers, SUITES[port] in run))
    return found


def main() -> int:
    found = findings(CRATES)
    for crate, port, implementers, covered in found:
        types = ", ".join(implementers)
        print(
            f"{'PASS' if covered else 'FAIL'}  {crate}: {port} ({types}) "
            f"{'runs' if covered else 'does not run'} engram_conformance::{SUITES[port]}!"
        )
    if not found:
        print("FAIL  no adapter implements a storage port: the check looked at nothing")
        return 1
    return 1 if any(not covered for *_, covered in found) else 0


if __name__ == "__main__":
    sys.exit(main())
