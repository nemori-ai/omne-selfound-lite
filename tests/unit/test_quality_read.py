"""Unit tests for the CRAP join in quality_read.

The script only joins two measurements it does not produce: per-line
execution counts from llvm-cov and per-function complexity from
rust-code-analysis. These tests pin the join, so removing the line filter or
the uncovered fallback turns them red.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "quality_read", Path(__file__).resolve().parents[2] / "scripts" / "quality_read.py"
)
assert SPEC and SPEC.loader
quality_read = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = quality_read
SPEC.loader.exec_module(quality_read)


def test_crap_grows_with_complexity_and_falls_with_coverage() -> None:
    # A fully covered function costs exactly its complexity.
    assert quality_read.crap(10.0, 1.0) == 10.0
    # An uncovered one costs comp^2 + comp.
    assert quality_read.crap(10.0, 0.0) == 110.0
    assert quality_read.crap(4.0, 0.5) < quality_read.crap(4.0, 0.0)


def test_line_counts_take_the_last_counted_segment_on_a_line() -> None:
    segments = [
        [10, 1, 3, True, True, False],
        [10, 20, 5, True, False, False],
        [11, 1, 0, True, True, False],
        [12, 1, 5, False, False, False],
    ]
    assert quality_read.line_counts(segments) == {10: 5, 11: 0}


def test_function_coverage_counts_only_lines_inside_the_span() -> None:
    counts = {1: 1, 2: 2, 3: 0, 4: 0, 5: 7}
    assert quality_read.span_coverage(counts, 1, 3) == 2 / 3
    assert quality_read.span_coverage(counts, 4, 4) == 0.0
    assert quality_read.span_coverage(counts, 9, 12) is None
