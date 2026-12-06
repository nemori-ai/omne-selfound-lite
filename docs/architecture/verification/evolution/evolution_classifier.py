"""Decide model-evolution classes with an SMT solver.

A constraint set denotes the set of values it admits. A change from C to C2 is

    WIDENING      C  entails C2, C2 does not entail C   existing data stays valid
    NARROWING     C2 entails C,  C does not entail C2   existing data must be rechecked
    EQUIVALENT    both entailments hold                 nothing to do
    INCOMPARABLE  neither holds                         existing data must be rechecked

This is theorem T-GALOIS-9 (`no_recheck_iff`) turned into a decision procedure:
"no recheck needed" holds exactly when every new constraint is a semantic
consequence of the old set, and entailment is one unsatisfiability query.

Run:
    uv run --no-project --python 3.12 --with z3-solver python evolution_classifier.py
"""

from __future__ import annotations

import sys
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum

import z3


class Direction(Enum):
    WIDENING = "WIDENING"
    NARROWING = "NARROWING"
    EQUIVALENT = "EQUIVALENT"
    INCOMPARABLE = "INCOMPARABLE"


@dataclass(frozen=True)
class NumberField:
    """An integer field: optional bounds, and whether a value must be present."""

    required: bool = False
    min_value: int | None = None
    max_value: int | None = None


@dataclass(frozen=True)
class TextField:
    """A string field: optional length bounds and an optional closed vocabulary."""

    required: bool = False
    min_length: int | None = None
    max_length: int | None = None
    allowed: frozenset[str] | None = None


@dataclass(frozen=True)
class Cardinality:
    """Degree bounds on one edge type in one direction. `max_degree=None` is unbounded."""

    min_degree: int = 0
    max_degree: int | None = None


def number_formula(spec: NumberField, present: z3.BoolRef, value: z3.ArithRef) -> z3.BoolRef:
    bounds = []
    if spec.min_value is not None:
        bounds.append(value >= spec.min_value)
    if spec.max_value is not None:
        bounds.append(value <= spec.max_value)
    when_present = z3.And(*bounds) if bounds else z3.BoolVal(True)
    return z3.And(z3.Implies(present, when_present), present if spec.required else z3.BoolVal(True))


def text_formula(spec: TextField, present: z3.BoolRef, value: z3.SeqRef) -> z3.BoolRef:
    bounds = []
    if spec.min_length is not None:
        bounds.append(z3.Length(value) >= spec.min_length)
    if spec.max_length is not None:
        bounds.append(z3.Length(value) <= spec.max_length)
    if spec.allowed is not None:
        bounds.append(z3.Or(*[value == z3.StringVal(word) for word in sorted(spec.allowed)]))
    when_present = z3.And(*bounds) if bounds else z3.BoolVal(True)
    return z3.And(z3.Implies(present, when_present), present if spec.required else z3.BoolVal(True))


def entails(premise: z3.BoolRef, conclusion: z3.BoolRef) -> bool:
    solver = z3.Solver()
    solver.add(premise, z3.Not(conclusion))
    verdict = solver.check()
    if verdict == z3.unknown:
        raise RuntimeError(f"solver returned unknown: {solver.reason_unknown()}")
    return verdict == z3.unsat


def classify(old: z3.BoolRef, new: z3.BoolRef) -> Direction:
    old_entails_new = entails(old, new)
    new_entails_old = entails(new, old)
    if old_entails_new and new_entails_old:
        return Direction.EQUIVALENT
    if old_entails_new:
        return Direction.WIDENING
    if new_entails_old:
        return Direction.NARROWING
    return Direction.INCOMPARABLE


def classify_number(old: NumberField, new: NumberField) -> Direction:
    present, value = z3.Bool("present"), z3.Int("value")
    return classify(number_formula(old, present, value), number_formula(new, present, value))


def classify_text(old: TextField, new: TextField) -> Direction:
    present, value = z3.Bool("present"), z3.String("value")
    return classify(text_formula(old, present, value), text_formula(new, present, value))


def needs_recheck(direction: Direction) -> bool:
    return direction in (Direction.NARROWING, Direction.INCOMPARABLE)


def syntactic_number_classifier(old: NumberField, new: NumberField) -> Direction:
    """A deliberately naive classifier: it looks at one axis and stops.

    It exists to show the check can fail. On a change that raises both bounds
    it answers WIDENING, and the SMT classifier answers INCOMPARABLE.
    """
    if (new.max_value or 0) > (old.max_value or 0):
        return Direction.WIDENING
    if (new.max_value or 0) < (old.max_value or 0):
        return Direction.NARROWING
    return Direction.EQUIVALENT


def cardinality_conjunction_satisfiable(specs: list[Cardinality]) -> bool:
    """Is there a degree that satisfies every spec in the conjunction?

    The effective constraint set is a conjunction (invariant I-7). A conjunction
    no degree can satisfy rejects every instance, so it is reported at
    declaration time instead of at the first write.
    """
    degree = z3.Int("degree")
    solver = z3.Solver()
    solver.add(degree >= 0)
    for spec in specs:
        solver.add(degree >= spec.min_degree)
        if spec.max_degree is not None:
            solver.add(degree <= spec.max_degree)
    return solver.check() == z3.sat


def guard_standing(guard: Callable[[z3.ArithRef, z3.ArithRef], z3.BoolRef]) -> str:
    """Classify a mutation guard over (current, proposed) integer values.

    DEAD    no transition satisfies it, so it blocks every mutation
    VACUOUS every transition satisfies it, so it blocks nothing
    LIVE    it admits some transitions and blocks others
    """
    current, proposed = z3.Int("current"), z3.Int("proposed")
    formula = guard(current, proposed)
    admits_some = z3.Solver()
    admits_some.add(formula)
    blocks_some = z3.Solver()
    blocks_some.add(z3.Not(formula))
    if admits_some.check() == z3.unsat:
        return "DEAD"
    if blocks_some.check() == z3.unsat:
        return "VACUOUS"
    return "LIVE"


def run_checks() -> list[tuple[str, object, object]]:
    return [
        (
            "raise max only",
            classify_number(NumberField(min_value=0, max_value=10), NumberField(min_value=0, max_value=20)),
            Direction.WIDENING,
        ),
        (
            "lower max only",
            classify_number(NumberField(min_value=0, max_value=10), NumberField(min_value=0, max_value=5)),
            Direction.NARROWING,
        ),
        (
            "raise both bounds",
            classify_number(NumberField(min_value=0, max_value=10), NumberField(min_value=5, max_value=20)),
            Direction.INCOMPARABLE,
        ),
        (
            "drop a redundant bound",
            classify_number(NumberField(min_value=3, max_value=3), NumberField(min_value=3, max_value=3)),
            Direction.EQUIVALENT,
        ),
        (
            "optional to required",
            classify_number(NumberField(required=False), NumberField(required=True)),
            Direction.NARROWING,
        ),
        (
            "required to optional",
            classify_number(NumberField(required=True), NumberField(required=False)),
            Direction.WIDENING,
        ),
        (
            "add an enum member",
            classify_text(
                TextField(allowed=frozenset({"draft", "active"})),
                TextField(allowed=frozenset({"draft", "active", "retired"})),
            ),
            Direction.WIDENING,
        ),
        (
            "remove an enum member",
            classify_text(
                TextField(allowed=frozenset({"draft", "active"})),
                TextField(allowed=frozenset({"draft"})),
            ),
            Direction.NARROWING,
        ),
        (
            "swap an enum member",
            classify_text(
                TextField(allowed=frozenset({"draft", "active"})),
                TextField(allowed=frozenset({"draft", "retired"})),
            ),
            Direction.INCOMPARABLE,
        ),
        (
            "length bound implied by the vocabulary",
            classify_text(
                TextField(allowed=frozenset({"a", "bb"})),
                TextField(allowed=frozenset({"a", "bb"}), max_length=2),
            ),
            Direction.EQUIVALENT,
        ),
        (
            "naive classifier disagrees on raise-both-bounds",
            syntactic_number_classifier(
                NumberField(min_value=0, max_value=10), NumberField(min_value=5, max_value=20)
            )
            != classify_number(NumberField(min_value=0, max_value=10), NumberField(min_value=5, max_value=20)),
            True,
        ),
        (
            "derived exactly-one and explicit at-most-one agree",
            cardinality_conjunction_satisfiable([Cardinality(1, 1), Cardinality(0, 1)]),
            True,
        ),
        (
            "derived at-least-one and explicit at-most-zero contradict",
            cardinality_conjunction_satisfiable([Cardinality(1, None), Cardinality(0, 0)]),
            False,
        ),
        (
            "monotone counter guard is live",
            guard_standing(lambda current, proposed: proposed >= current),
            "LIVE",
        ),
        (
            "contradictory guard is dead",
            guard_standing(lambda current, proposed: z3.And(proposed > current, proposed < current)),
            "DEAD",
        ),
        (
            "tautological guard is vacuous",
            guard_standing(lambda current, proposed: z3.Or(proposed >= current, proposed < current)),
            "VACUOUS",
        ),
    ]


def main() -> int:
    failures = 0
    for name, actual, expected in run_checks():
        ok = actual == expected
        failures += 0 if ok else 1
        shown = actual.value if isinstance(actual, Direction) else actual
        print(f"{'PASS' if ok else 'FAIL'}  {name}: {shown}")
    print(f"z3 {z3.get_version_string()}  checks={len(run_checks())}  failures={failures}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
