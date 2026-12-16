"""Write the SMT classifier's verdicts on field and degree-bound changes.

The kernel classifies an evolution by its structure; the SMT classifier in
the evolution verification decides the same question by entailment. This
script asks the latter about every pair of definitions on the two axes the
two share, a field's presence and a degree bound, and writes the answers
for the kernel's contract test to compare against:

    uv run --no-project --python 3.12 --with z3-solver \
        python scripts/evolve_answers.py \
        > rust/crates/engram-kernel/tests/fixtures/evolve-answers.json
"""

from __future__ import annotations

import itertools
import json
import pathlib
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "docs/architecture/verification/evolution"))

import evolution_classifier as smt  # noqa: E402  # pyright: ignore[reportMissingImports]
import z3  # noqa: E402  # pyright: ignore[reportMissingImports]

# Degree bounds as the kernel writes them: a minimum and an optional maximum.
MINIMA = range(4)
MAXIMA = [None, 0, 1, 2, 3]


def bound(minimum: int, maximum: int | None, degree: z3.ArithRef) -> z3.BoolRef:
    held = [degree >= minimum]
    if maximum is not None:
        held.append(degree <= maximum)
    return z3.And(degree >= 0, *held)


def main() -> int:
    fields = []
    for old, new in itertools.product([False, True], repeat=2):
        direction = smt.classify_number(
            smt.NumberField(required=old), smt.NumberField(required=new)
        )
        fields.append({"old_required": old, "new_required": new, "class": direction.value})
    bounds = [(low, high) for low in MINIMA for high in MAXIMA if high is None or low <= high]
    degrees = []
    degree = z3.Int("degree")
    for (old_min, old_max), (new_min, new_max) in itertools.product(bounds, repeat=2):
        direction = smt.classify(bound(old_min, old_max, degree), bound(new_min, new_max, degree))
        degrees.append(
            {
                "old": {"min": old_min, "max": old_max},
                "new": {"min": new_min, "max": new_max},
                "class": direction.value,
            }
        )
    json.dump({"fields": fields, "degrees": degrees}, sys.stdout, indent=1)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
