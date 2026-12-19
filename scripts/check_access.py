#!/usr/bin/env python3
"""Check that only engram-access decides, that the data plane stands
without the boundary, and that the cipher and the master key stay in the
data plane.

An access decision is made in one place: `engram_access::decide`. Another
crate that defined its own decision would let two answers to the same
question drift apart, and one that read who may do what from anything but
the grants kept in the log would have a second source of permissions. The
data plane, in turn, is reached through the boundary and must not depend on
it, so that what it decides holds whoever calls it.

Content is sealed in one place, so that no plaintext copy and no second
way of opening it can appear elsewhere. The cipher crates are a dependency
of engram-data alone, and the master key's two operations, wrapping and
unwrapping a key, are asked of the master-key port by engram-data alone:
another crate may implement the port, but not call it.

Five rules, one line each, PASS or FAIL:

* no crate but engram-access defines a free function named `decide`, the
  decision's own name (a method may share it and hand the question on),
  and no crate tests a verb against a set of verbs it holds, as tokens did
  before there were grants;
* no crate but engram-access and the two that hold the grant table builds a
  grant set from anything but what it reads;
* engram-data's manifest does not depend on engram-boundary;
* no crate but engram-data names `aes-gcm` or `aes-kw` in its manifest;
* no crate but engram-data imports the `MasterKeys` trait except to
  implement it, and none calls `wrap` or `unwrap(&` on anything outside an
  `impl MasterKeys for` block or its tests.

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
DATA = "engram-data"
CIPHER_CRATES = ("aes-gcm", "aes-kw")
# A call of one of the master key's two operations: `wrap` with an argument,
# or `unwrap` with a borrowed one (`Option::unwrap` takes none).
KEY_OPERATION = re.compile(r"\.\s*(?:wrap\s*\(|unwrap\s*\(\s*&)")
PORT_IMPL = re.compile(r"\bimpl\s+MasterKeys\s+for\b")
PORT_NAMED = re.compile(r"\bMasterKeys\b")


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


def manifest_names(manifest: Path, names: tuple[str, ...]) -> list[str]:
    """The `names` a manifest lists in any table of dependencies."""
    table = ""
    found = []
    for line in manifest.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            table = stripped.strip("[]").strip()
        elif table.endswith("dependencies"):
            for name in names:
                if re.match(rf"{re.escape(name)}\b", stripped):
                    found.append(name)
    return found


def cipher_outside(crates: Path) -> list[str]:
    """Every crate but engram-data whose manifest names a cipher crate."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "Cargo.toml").is_file()):
        if crate.name == DATA:
            continue
        for name in manifest_names(crate / "Cargo.toml", CIPHER_CRATES):
            found.append(f"{crate.name} depends on {name}")
    return found


def blocks(text: str, opener: re.Pattern[str]) -> list[tuple[int, int]]:
    """The spans of the brace-delimited blocks that start at `opener`."""
    spans = []
    for match in opener.finditer(text):
        start = text.find("{", match.end())
        if start < 0:
            continue
        depth = 0
        for index in range(start, len(text)):
            if text[index] == "{":
                depth += 1
            elif text[index] == "}":
                depth -= 1
                if depth == 0:
                    spans.append((match.start(), index + 1))
                    break
    return spans


TESTS = re.compile(r"#\[cfg\(test\)\]\s*mod\s+\w+")


def within(at: int, spans: list[tuple[int, int]]) -> bool:
    return any(begin <= at < end for begin, end in spans)


def port_callers(crates: Path) -> list[str]:
    """Every place outside engram-data that calls the master key's
    operations or imports the port to call it."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        if crate.name == DATA:
            continue
        for source in sources(crate):
            text = without_comments(source.read_text(encoding="utf-8"))
            allowed = blocks(text, PORT_IMPL) + blocks(text, TESTS)
            where = source.relative_to(crates)
            for match in KEY_OPERATION.finditer(text):
                if not within(match.start(), allowed):
                    line = text.count("\n", 0, match.start()) + 1
                    found.append(f"{where}:{line} calls a master key operation")
            implements = PORT_IMPL.search(text) is not None
            for match in PORT_NAMED.finditer(text):
                if implements or within(match.start(), allowed):
                    continue
                line = text.count("\n", 0, match.start()) + 1
                found.append(f"{where}:{line} names the master-key port without implementing it")
    return found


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
        (
            "cipher-in-data",
            [f"{problem}; only {DATA} seals" for problem in cipher_outside(CRATES)],
        ),
        (
            "master-key-in-data",
            [f"{problem}; only {DATA}'s keyring asks it" for problem in port_callers(CRATES)],
        ),
    ]
    for label, problems in rules:
        print(f"{'FAIL' if problems else 'PASS'}  {label}")
        for problem in problems:
            print(f"      {problem}")
    return 1 if any(problems for _, problems in rules) else 0


if __name__ == "__main__":
    sys.exit(main())
