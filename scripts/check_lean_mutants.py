#!/usr/bin/env python3
"""Show that the Lean model fails when a protected definition is weakened.

Each mutant weakens one definition in a copy of the algebra project and must
make `lake build` fail in the named module. Before mutating, the script checks
that the source carries no `sorry` or `admit` and no declared axiom.

Usage:
    python3 scripts/check_lean_mutants.py

Exit code 0 when every mutant fails the build, 1 otherwise, 2 when `lake` is
not on PATH.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ALGEBRA = ROOT / "docs/architecture/verification/algebra"


@dataclass(frozen=True)
class Mutant:
    name: str
    module: str
    old: str
    new: str


MUTANTS = [
    Mutant(
        "commit-skips-check",
        "OmneModel/Transaction.lean",
        "if ok s' then s' else s",
        "if ok s' then s' else s'",
    ),
    Mutant(
        "bump-off-by-one",
        "OmneModel/Aggregate.lean",
        "| [] => [(k, 1)]",
        "| [] => [(k, 2)]",
    ),
    Mutant(
        "gap-lists-the-covered",
        "OmneModel/Capability.lean",
        "need.filter (fun c => !covered provides bs c)",
        "need.filter (fun c => covered provides bs c)",
    ),
    Mutant(
        "effect-hits-every-id",
        "OmneModel/Text.lean",
        "fun i => if i = e.1 then e.2 else s i",
        "fun i => if i = e.1 then e.2 else e.2",
    ),
    Mutant(
        "projection-keeps-watermark",
        "OmneModel/Projection.lean",
        "if i = v.wm then ⟨v.wm + 1, f v.val e⟩ else v",
        "if i = v.wm then ⟨v.wm, f v.val e⟩ else v",
    ),
    Mutant(
        "content-put-overwrites",
        "OmneModel/Content.lean",
        "| some old => old",
        "| some _ => bytes",
    ),
    Mutant(
        "immutable-overwrite-allowed",
        "OmneModel/Policy.lean",
        "| .immutable => false",
        "| .immutable => true",
    ),
    Mutant(
        "full-lineage-without-history",
        "OmneModel/Policy.lean",
        "| .full => historyAtLeastVersioned h",
        "| .full => true",
    ),
]

BANNED = re.compile(r"\b(sorry|admit)\b|^axiom\s", re.MULTILINE)
OUTPUT_TAIL = 30


def preflight() -> list[str]:
    problems = []
    for path in sorted(ALGEBRA.rglob("*.lean")):
        text = path.read_text(encoding="utf-8")
        for match in BANNED.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            problems.append(f"{path.relative_to(ALGEBRA)}:{line} uses {match.group(0).strip()}")
    return problems


def build(tree: Path) -> tuple[int, str]:
    proc = subprocess.run(
        ["lake", "build"],
        cwd=tree,
        capture_output=True,
        text=True,
        timeout=1800,
        check=False,
    )
    return proc.returncode, proc.stdout + proc.stderr


def main() -> int:
    if shutil.which("lake") is None:
        print("FAIL  lake is not on PATH")
        return 2

    problems = preflight()
    if problems:
        print("FAIL  preflight")
        for problem in problems:
            print(f"      {problem}")
        return 1
    print("PASS  preflight            no sorry, no admit, no axiom")

    failed = False
    with tempfile.TemporaryDirectory(prefix="lean-mutants-") as directory:
        for index, mutant in enumerate(MUTANTS):
            tree = Path(directory) / f"mutant-{index}"
            shutil.copytree(ALGEBRA, tree)
            path = tree / mutant.module
            text = path.read_text(encoding="utf-8")
            if mutant.old not in text:
                print(f"FAIL  {mutant.name:<24} stale mutant: text not found in {mutant.module}")
                failed = True
                continue
            path.write_text(text.replace(mutant.old, mutant.new, 1), encoding="utf-8")
            code, output = build(tree)
            red = code != 0 and mutant.module.split("/")[-1] in output
            print(f"{'PASS' if red else 'FAIL'}  {mutant.name:<24} {mutant.module}")
            if not red:
                print("\n".join(output.strip().splitlines()[-OUTPUT_TAIL:]))
                failed = True

    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
