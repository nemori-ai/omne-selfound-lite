#!/usr/bin/env python3
"""Structural readings: coverage, complexity, and their CRAP join.

This script measures and joins; it does not judge and it is not a gate. Two
external measurements feed it:

* per-line execution counts from `cargo llvm-cov --json` (Rust tests only;
  a process started by the end-to-end suite is not merged into the report,
  so `engram-mcp` and `engramd` read as uninstrumented here);
* per-function cyclomatic and cognitive complexity from
  `rust-code-analysis-cli`.

CRAP = comp^2 * (1 - coverage)^3 + comp, with coverage 0 when a function's
lines carry no execution data at all.

Usage:
    python3 scripts/quality_read.py                 # measure and report
    python3 scripts/quality_read.py --report-only   # reuse the last JSON
    python3 scripts/quality_read.py --json          # machine output
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUST = ROOT / "rust"
OUT = ROOT / "tmp" / "quality"
COVERAGE = OUT / "coverage.json"
COMPLEXITY = OUT / "rca"


ComplexRow = tuple[str, str, int, int, float, float]


@dataclass(frozen=True)
class Reading:
    file: str
    function: str
    start: int
    end: int
    cyclomatic: float
    cognitive: float
    coverage: float | None
    crap: float


def crap(complexity: float, coverage: float) -> float:
    return complexity**2 * (1.0 - coverage) ** 3 + complexity


def line_counts(segments: list[list[object]]) -> dict[int, int]:
    """The last counted segment on a line carries that line's count."""
    counts: dict[int, int] = {}
    for segment in segments:
        line, _column, count, has_count = segment[0], segment[1], segment[2], segment[3]
        if has_count:
            counts[int(line)] = int(count)  # type: ignore[arg-type]
    return counts


def span_coverage(counts: dict[int, int], start: int, end: int) -> float | None:
    inside = [count for line, count in counts.items() if start <= line <= end]
    if not inside:
        return None
    return sum(1 for count in inside if count > 0) / len(inside)


def coverage_by_file(document: dict) -> dict[str, dict[int, int]]:
    files: dict[str, dict[int, int]] = {}
    for entry in document["data"][0]["files"]:
        files[entry["filename"]] = line_counts(entry["segments"])
    return files


def walk_spaces(space: dict, path: str, found: list[ComplexRow]) -> None:
    metrics = space.get("metrics", {})
    if space.get("kind") == "function":
        found.append(
            (
                path,
                str(space.get("name", "")),
                int(space.get("start_line", 0)),
                int(space.get("end_line", 0)),
                float(metrics.get("cyclomatic", {}).get("sum", 0.0)),
                float(metrics.get("cognitive", {}).get("sum", 0.0)),
            )
        )
    for child in space.get("spaces", []):
        walk_spaces(child, path, found)


def complexity_by_file(directory: Path) -> list[ComplexRow]:
    found: list[tuple[str, str, int, int, float, float]] = []
    for path in sorted(directory.rglob("*.json")):
        document = json.loads(path.read_text(encoding="utf-8"))
        walk_spaces(document, document.get("name", str(path)), found)
    return found


def readings(coverage: dict, complexity: list[ComplexRow]) -> list[Reading]:
    counts = coverage_by_file(coverage)
    result: list[Reading] = []
    for path, name, start, end, cyclomatic, cognitive in complexity:
        absolute = Path(path)
        if not absolute.is_absolute():
            absolute = ROOT / absolute
        file_counts = counts.get(str(absolute))
        coverage_fraction = span_coverage(file_counts, start, end) if file_counts else None
        used = coverage_fraction if coverage_fraction is not None else 0.0
        result.append(
            Reading(
                file=path,
                function=name,
                start=start,
                end=end,
                cyclomatic=cyclomatic,
                cognitive=cognitive,
                coverage=coverage_fraction,
                crap=crap(cyclomatic, used),
            )
        )
    return result


def measure() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "cargo",
            "llvm-cov",
            "--manifest-path",
            str(RUST / "Cargo.toml"),
            "--workspace",
            "--json",
            "--output-path",
            str(COVERAGE),
        ],
        check=True,
    )
    if COMPLEXITY.exists():
        shutil.rmtree(COMPLEXITY)
    COMPLEXITY.mkdir(parents=True)
    subprocess.run(
        [
            "rust-code-analysis-cli",
            "-p",
            str(RUST / "crates"),
            "-p",
            str(RUST / "tools"),
            "-I",
            "*.rs",
            "-m",
            "-O",
            "json",
            "-o",
            str(COMPLEXITY),
        ],
        check=True,
        stdout=subprocess.DEVNULL,
    )


def report(rows: list[Reading], top: int, as_json: bool) -> None:
    rows = sorted(rows, key=lambda row: row.crap, reverse=True)

    def shown(path: str) -> str:
        candidate = Path(path)
        if not candidate.is_absolute():
            candidate = ROOT / candidate
        return candidate.relative_to(ROOT / "rust").as_posix()

    instrumented = {shown(row.file) for row in rows}
    if as_json:
        print(
            json.dumps(
                [
                    {
                        "file": shown(row.file),
                        "function": row.function,
                        "start": row.start,
                        "end": row.end,
                        "cyclomatic": row.cyclomatic,
                        "cognitive": row.cognitive,
                        "coverage": row.coverage,
                        "crap": round(row.crap, 2),
                    }
                    for row in rows[:top]
                ],
                indent=2,
            )
        )
        return
    print(
        f"{'file':52} {'function':28} {'lines':>10} {'comp':>6} {'cog':>6} {'cov':>7} {'CRAP':>7}"
    )
    for row in rows[:top]:
        file = shown(row.file)
        cov = "n/a" if row.coverage is None else f"{row.coverage * 100:.0f}%"
        print(
            f"{file:52} {row.function[:28]:28} {row.start:>4}-{row.end:<5} "
            f"{row.cyclomatic:>6.1f} {row.cognitive:>6.1f} {cov:>7} {row.crap:>7.1f}"
        )
    print(f"\n{len(rows)} functions measured over {len(instrumented)} files.")
    print(
        "Not covered here: tests/e2e process coverage is not merged; "
        "engram-mcp and engramd read as uninstrumented."
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report-only", action="store_true", help="reuse the last JSON files")
    parser.add_argument("--top", type=int, default=25, help="rows to print (default 25)")
    parser.add_argument("--json", action="store_true", help="print machine-readable rows")
    args = parser.parse_args()
    if not args.report_only:
        measure()
    coverage = json.loads(COVERAGE.read_text(encoding="utf-8"))
    report(readings(coverage, complexity_by_file(COMPLEXITY)), args.top, args.json)
    return 0


if __name__ == "__main__":
    sys.exit(main())
