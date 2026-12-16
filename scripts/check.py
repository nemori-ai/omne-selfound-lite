#!/usr/bin/env python3
"""Run the repository's check tiers, cheap before expensive.

Tiers:

  t0  design      documents, links, resident card, domain-page headings,
                  orphan pages, ubiquitous-language table
  t1  static      commit attribution; the harness plugin's members and text;
                  formatter, linter and type checker per language present
  t2  negative    every check is made to fail on a deliberately broken copy
  t3  formal      Lean build, TLA+ and Alloy model checking, SHACL, SMT
  t4  unit        pytest tests/unit, including property tests
  t5  contract    pytest tests/contract
  t6  integration pytest tests/integration, against real stores
  t7  e2e         pytest tests/e2e, through the published faces

Usage:
    python3 scripts/check.py                 # t0 through t3, stop at the first red
    python3 scripts/check.py --tier t4       # one tier
    python3 scripts/check.py --all           # every tier
    python3 scripts/check.py --all --no-fail-fast
    python3 scripts/check.py --strict        # EMPTY counts as a failure

A lane whose language tree has no sources reports EMPTY. A lane whose test
directory does not exist reports SKIP. Neither counts as a pass; --strict turns
EMPTY into a failure. Exit code 0 only when every selected step passed.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TIERS = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7"]
DEFAULT_TIERS = ["t0", "t1", "t2", "t3"]
OUTPUT_TAIL = 60


@dataclass(frozen=True)
class Step:
    tier: str
    name: str
    command: list[str]
    skip: str = ""
    empty_on: int | None = None


def rust_sources() -> list[Path]:
    root = ROOT / "rust"
    return sorted(root.rglob("*.rs")) if root.exists() else []


def web_package() -> Path | None:
    marker = ROOT / "web/package.json"
    return marker if marker.exists() else None


def pytest_step(tier: str, kind: str) -> Step:
    lane = ROOT / "tests" / kind
    if not lane.exists():
        return Step(tier, f"{kind}", [], skip=f"tests/{kind}/ does not exist")
    return Step(tier, kind, ["uv", "run", "pytest", f"tests/{kind}", "-q"], empty_on=5)


def steps() -> list[Step]:
    table = [
        Step("t0", "documents", [sys.executable, "scripts/check_docs.py"]),
        Step("t0", "design", [sys.executable, "scripts/check_design.py"]),
        Step("t1", "python-format", ["uv", "run", "ruff", "format", "--check", "scripts", "tests"]),
        Step("t1", "python-lint", ["uv", "run", "ruff", "check", "scripts", "tests"]),
        Step("t1", "commit-attribution", [sys.executable, "scripts/check_commits.py"]),
        Step("t1", "plugin", [sys.executable, "scripts/check_plugin.py"]),
        Step("t1", "python-types", ["uv", "run", "pyright"]),
        Step(
            "t1",
            "rust-manifest",
            [
                "cargo",
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--manifest-path",
                "rust/Cargo.toml",
            ],
        ),
    ]

    if rust_sources():
        table += [
            Step(
                "t1",
                "rust-format",
                ["cargo", "fmt", "--manifest-path", "rust/Cargo.toml", "--all", "--check"],
            ),
            Step(
                "t1",
                "rust-lint",
                [
                    "cargo",
                    "clippy",
                    "--manifest-path",
                    "rust/Cargo.toml",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            Step(
                "t1",
                "rust-contract",
                [
                    "cargo",
                    "run",
                    "--quiet",
                    "--manifest-path",
                    "rust/Cargo.toml",
                    "-p",
                    "contract-gen",
                    "--",
                    "--check",
                ],
            ),
            Step(
                "t1",
                "rust-dependencies",
                [
                    "cargo",
                    "deny",
                    "--manifest-path",
                    "rust/Cargo.toml",
                    "check",
                    "advisories",
                    "licenses",
                    "sources",
                ],
            ),
            Step("t1", "rust-conformance", [sys.executable, "scripts/check_conformance.py"]),
            Step("t1", "rust-access", [sys.executable, "scripts/check_access.py"]),
        ]
    else:
        table.append(Step("t1", "rust", [], skip="no .rs source yet"))

    if web_package():
        table += [
            Step("t1", "web-types", ["npm", "--prefix", "web", "run", "typecheck"]),
            Step("t1", "web-lint", ["npm", "--prefix", "web", "run", "lint"]),
        ]
    else:
        table.append(Step("t1", "web", [], skip="web/ is absent"))

    table += [
        Step("t2", "negative-controls", [sys.executable, "scripts/check_negative_controls.py"]),
        Step("t2", "lean-mutants", [sys.executable, "scripts/check_lean_mutants.py"]),
        Step("t3", "formal", ["scripts/check_formal.sh"]),
        *(
            [
                Step(
                    "t4",
                    "rust-unit",
                    [
                        "cargo",
                        "test",
                        "--manifest-path",
                        "rust/Cargo.toml",
                        "--workspace",
                        "--locked",
                        "--lib",
                    ],
                )
            ]
            if rust_sources()
            else []
        ),
        pytest_step("t4", "unit"),
        *(
            [
                Step(
                    "t5",
                    "rust-tests",
                    [
                        "cargo",
                        "test",
                        "--manifest-path",
                        "rust/Cargo.toml",
                        "--workspace",
                        "--locked",
                        "--tests",
                    ],
                )
            ]
            if rust_sources()
            else []
        ),
        pytest_step("t5", "contract"),
        pytest_step("t6", "integration"),
        pytest_step("t7", "e2e"),
        # The same suite with every daemon started on the SQLite composition.
        # The script prints how many file-backend tests it skips there.
        Step(
            "t7",
            "e2e-sqlite",
            ["env", "ENGRAM_E2E_COMPOSITION=sqlite", "uv", "run", "pytest", "tests/e2e", "-q"],
        )
        if (ROOT / "tests" / "e2e").exists()
        else Step("t7", "e2e-sqlite", [], skip="tests/e2e/ does not exist"),
    ]
    return table


def ensure_toolchain_path() -> None:
    """Put a keg-only rustup install on PATH when cargo is not already there."""
    if shutil.which("cargo"):
        return
    for directory in (Path.home() / ".cargo/bin", Path("/opt/homebrew/opt/rustup/bin")):
        if (directory / "cargo").exists():
            os.environ["PATH"] = f"{directory}{os.pathsep}{os.environ['PATH']}"
            return


def run(step: Step, strict: bool) -> tuple[str, str]:
    if step.skip:
        return "SKIP", step.skip
    started = time.monotonic()
    try:
        proc = subprocess.run(
            step.command,
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=3600,
            check=False,
        )
    except FileNotFoundError:
        return "FAIL", f"command not found: {step.command[0]}"
    elapsed = time.monotonic() - started
    output = proc.stdout + proc.stderr
    if step.empty_on is not None and proc.returncode == step.empty_on:
        detail = (
            "no cases collected" if strict else "no cases collected (not a pass under --strict)"
        )
        return ("EMPTY" if not strict else "FAIL"), f"{detail}, {elapsed:.1f}s"
    if proc.returncode != 0:
        tail = "\n".join(output.strip().splitlines()[-OUTPUT_TAIL:])
        return "FAIL", f"exit {proc.returncode}, {elapsed:.1f}s\n{tail}"
    return "PASS", f"{elapsed:.1f}s"


def main() -> int:
    parser = argparse.ArgumentParser(description="Run the check tiers cheap-to-expensive.")
    parser.add_argument("--tier", action="append", choices=TIERS, default=None)
    parser.add_argument("--all", action="store_true")
    parser.add_argument("--strict", action="store_true")
    parser.add_argument("--no-fail-fast", action="store_true")
    options = parser.parse_args()

    ensure_toolchain_path()
    selected = TIERS if options.all else (options.tier or DEFAULT_TIERS)
    results = []
    failed = False
    for step in steps():
        if step.tier not in selected:
            continue
        status, detail = run(step, options.strict)
        results.append((step, status, detail))
        print(
            f"[{step.tier}] {step.name:<18} {status:<5} {detail.splitlines()[0] if detail else ''}"
        )
        if status == "FAIL":
            print(detail)
            failed = True
            if not options.no_fail_fast and not options.all:
                break
    print()
    counts: dict[str, int] = {}
    for _, status, _ in results:
        counts[status] = counts.get(status, 0) + 1
    print(
        "summary: "
        + ", ".join(
            f"{status} {counts[status]}"
            for status in ("PASS", "EMPTY", "SKIP", "FAIL")
            if status in counts
        )
    )
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
