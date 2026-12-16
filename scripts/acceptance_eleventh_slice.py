#!/usr/bin/env python3
"""End-to-end acceptance for the eleventh run: encryption, erasure, reclaim,
backup and restore.

Every criterion runs against real daemons on real files over real HTTP, or
runs the suite that does, and prints one PASS, FAIL or NOT RUN line with the
evidence that decided it. A criterion that was not run is never counted as
passing.

First acceptance run: encryption, keys and erasure
    C1   ten runs pass as they did, but for the listed exceptions
    C2   the supply-chain gate: advisories, licences, sources; tests locked
    C3   the key role: one conformance case per cell, on both backends
    C4   the master key: generated beside the data root, never in it
    C5   no plaintext in the authoritative copies
    C6   content encrypted per chunk; reading a range opens its chunks only
    C7   the erasure decision: one case per row of its table
    C8   erasure is total: every copy, every read shape, both compositions
    C9   erasure is closed under replay
    C10  policy answers by composition and tenant facts
    C11  rotation and the key-store backup
    C12  the face: 28 tools, the erasure tool, four error codes, lost grounding
    C13  a real agent erases a person's record as asked
    C14  the cost of a write: at most 1.5 times the start commit's

Second acceptance run: reclaim, baselines, backup and restore
    C15  the maintenance mark and the backup hold, both backends
    C16  reclaim: what stays, what goes, the ledger shrinks
    C17  reclaim under crashes; the order the protocol model ruled
    C18  old plaintext records retire once their prefix is reclaimed
    C19  backup while serving, restore into an empty root, verified
    C20  verify a serving tenant; export a tenant's content
    C21  bytes no one references are swept, leaving no dangling reference
    C22  a real agent works on, and speaks honestly about, a reclaimed item
    C23  the face across all runs; the first acceptance run rerun on the head
    C24  static checks: the cipher crates and the master key stay in one crate
    C25  the whole-run readings and mutation dispositions are on file

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.

Usage:
    python3 scripts/acceptance_eleventh_slice.py
    python3 scripts/acceptance_eleventh_slice.py --with-host <harness checkout> --with-agent
    python3 scripts/acceptance_eleventh_slice.py --only C14
"""

from __future__ import annotations

import argparse
import os
import pathlib
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))
sys.path.insert(0, str(REPO / "scripts"))

import acceptance_seventh_slice as seventh  # noqa: E402

check = seventh.check
not_run = seventh.not_run
criterion = seventh.criterion
ran = seventh.ran
FAILURES = seventh.FAILURES
NOT_RUN = seventh.NOT_RUN
COMPOSITIONS = seventh.COMPOSITIONS
EVIDENCE = REPO / "tmp" / "longrun-line" / "evidence"
# The start commit's program, kept for C14: the criterion is the ratio
# measured in the same run against this binary.
START_BINARY = EVIDENCE / "bin" / "engramd"

# Every criterion of the two acceptance runs, in the spec's order.
CRITERIA = [
    "C1",
    "C2",
    "C3",
    "C4",
    "C5",
    "C6",
    "C7",
    "C8",
    "C9",
    "C10",
    "C11",
    "C12",
    "C13",
    "C14",
    "C15",
    "C16",
    "C17",
    "C18",
    "C19",
    "C20",
    "C21",
    "C22",
    "C23",
    "C24",
    "C25",
]


def spellings(needle: bytes) -> dict[str, bytes]:
    """The ways a copy may keep `needle`: as its bytes; as lowercase hex,
    which is how the file backend's checkpoint keeps keys and values; and
    reversed, which is how a finite-state term dictionary may lay out a run
    of single transitions."""
    return {"bytes": needle, "hex": needle.hex().encode(), "reversed": needle[::-1]}


def scan(roots: list[pathlib.Path], needles: list[bytes]) -> dict[bytes, list[str]]:
    """For each needle, where under `roots` it was found, as
    `<path> (<spelling>)`; a needle found nowhere maps to an empty list.

    The one way this run answers "can this string be found on disk": every
    regular file is read in full, as bytes, nothing decoded and nothing
    skipped. A copy that keeps its data compressed can hide a needle from
    any byte scan, so a check that wants "not found" first shows, in the
    same scenario, that the scan finds the needle in that copy.
    """
    hits: dict[bytes, list[str]] = {needle: [] for needle in needles}
    for root in roots:
        if root.is_file():
            candidates = [root]
        else:
            candidates = [
                pathlib.Path(directory) / name
                for directory, _, names in os.walk(root)
                for name in names
            ]
        for path in candidates:
            if not path.is_file() or path.is_symlink():
                continue
            try:
                data = path.read_bytes()
            except OSError:
                continue
            for needle in needles:
                for spelling, form in spellings(needle).items():
                    if form in data:
                        hits[needle].append(f"{path} ({spelling})")
    return hits


def main() -> int:
    parser = argparse.ArgumentParser(description="Acceptance of the eleventh run.")
    parser.add_argument("--with-host", type=pathlib.Path, help="an omne-harness-lite checkout")
    parser.add_argument("--with-agent", action="store_true", help="run the real agent criteria")
    parser.add_argument(
        "--agent-out", type=pathlib.Path, help="where the agent criteria keep transcripts"
    )
    parser.add_argument("--only", help="comma-separated criteria to run, for example C14")
    arguments = parser.parse_args()
    only = set(arguments.only.split(",")) if arguments.only else None

    def wanted(name: str) -> bool:
        return only is None or name in only

    for name in CRITERIA:
        if wanted(name):
            not_run(name, "the slice that builds this criterion has not landed yet")
    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(sorted(set(FAILURES)))}")
        return 1
    if NOT_RUN:
        print(f"every criterion that ran holds; not run: {len(NOT_RUN)}")
        return 3
    print("all eleventh-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
