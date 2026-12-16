#!/usr/bin/env python3
"""Check that only engram-access decides, and that the data plane stands
without the boundary.

An access decision is made in one place: `engram_access::decide`. Another
crate that defined its own decision would let two answers to the same
question drift apart, and one that read who may do what from anything but
the grants kept in the log would have a second source of permissions. The
data plane, in turn, is reached through the boundary and must not depend on
it, so that what it decides holds whoever calls it.

Three rules, one line each, PASS or FAIL:

* no crate but engram-access defines a free function named `decide`, the
  decision's own name (a method may share it and hand the question on),
  and no crate tests a verb against a set of verbs it holds, as tokens did
  before there were grants;
* no crate but engram-access and the two that hold the grant table builds a
  grant set from anything but what it reads;
* engram-data's manifest does not depend on engram-boundary.

Usage:
    python3 scripts/check_access.py

Exit code 0 when every rule holds, 1 otherwise.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "rust" / "crates"
ACCESS = "engram-access"
# A free function named as the decision is: a method takes `self` and is
# not one.
DECIDES = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+decide\s*\(([^)]*)\)", re.MULTILINE
)
# A permission read off a set of verbs instead of the grants.
VERB_SET = re.compile(r"\bverbs\s*\.\s*(?:contains|iter\s*\(\s*\)\s*\.\s*any)\s*\(")
# The crates that keep the grant table or read it: the boundary holds a
# deployment's initial grants, the data plane folds the log's, and the face
# gives the data plane's grants to the decision with or without boundaries.
GRANT_KEEPERS = {"engram-boundary", "engram-data", "engram-mcp", ACCESS}
BUILDS_GRANTS = re.compile(r"\bGrantSet::new\s*\(")


def without_comments(source: str) -> str:
    return re.sub(r"//[^\n]*", "", source)


def sources(crate: Path) -> list[Path]:
    return sorted((crate / "src").rglob("*.rs"))


def deciders(crates: Path) -> list[tuple[str, str]]:
    """(crate, function) for every access decision outside engram-access.
    A method takes `self` and is not a free function: it may delegate."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        if crate.name == ACCESS:
            continue
        for source in sources(crate):
            text = without_comments(source.read_text(encoding="utf-8"))
            for parameters in DECIDES.findall(text):
                if "self" not in parameters:
                    found.append((crate.name, "a free function `decide`"))
            if VERB_SET.search(text):
                found.append((crate.name, "a permission read off a set of verbs"))
    return found


def grant_builders(crates: Path) -> list[str]:
    """Every crate outside the grant keepers that builds a grant set."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        if crate.name in GRANT_KEEPERS:
            continue
        for source in sources(crate):
            if BUILDS_GRANTS.search(without_comments(source.read_text(encoding="utf-8"))):
                found.append(f"{crate.name} ({source.relative_to(crates)})")
    return found


def data_on_boundary(crates: Path) -> bool:
    """Whether engram-data's manifest names engram-boundary in a table of
    dependencies it builds with."""
    table = ""
    for line in (crates / "engram-data" / "Cargo.toml").read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            table = stripped.strip("[]").strip()
        elif table in ("dependencies", "build-dependencies") and re.match(
            r"engram-boundary\b", stripped
        ):
            return True
    return False


def main() -> int:
    """Print each rule as `PASS  <label>` or `FAIL  <label>`, then what broke
    it."""
    rules = [
        (
            "access-decision",
            [f"{crate} defines {name}; only {ACCESS} decides" for crate, name in deciders(CRATES)],
        ),
        (
            "grant-source",
            [
                f"{crate} builds a grant set; permissions come only from the grant table"
                for crate in grant_builders(CRATES)
            ],
        ),
        (
            "data-without-boundary",
            ["engram-data depends on engram-boundary"] if data_on_boundary(CRATES) else [],
        ),
    ]
    for label, problems in rules:
        print(f"{'FAIL' if problems else 'PASS'}  {label}")
        for problem in problems:
            print(f"      {problem}")
    return 1 if any(problems for _, problems in rules) else 0


if __name__ == "__main__":
    sys.exit(main())
