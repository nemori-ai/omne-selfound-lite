"""The judge of the build-structure scenario refuses what it should.

A scenario that holds says something only if its judge can say no. Each
case here changes one thing about a store and an answer that hold, and the
judge must then name exactly the check that thing breaks.
"""

from __future__ import annotations

import pathlib
import sys

import pytest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "scripts"))

from agent_acceptance import (  # pyright: ignore[reportMissingImports]
    OWNERSHIP_NOTE,
    Structure,
    judge_structure,
)

NODES = (
    ("person", "lin-hao"),
    ("person", "chen-yu"),
    ("person", "wu-min"),
    ("component", "retention-service"),
    ("component", "search-indexer"),
    ("decision", "d-7"),
    ("decision", "d-9"),
)
GOOD = Structure(frozenset({"node", "edge"}), NODES, edges=5, grounded=12)
RIGHT = f"owner=Lin Hao; note={OWNERSHIP_NOTE}"
WALKED = ["type_list", "graph_walk", "node_read"]


def not_held(built: Structure, reply: str, calls: list[str]) -> list[str]:
    return [name for name, held in judge_structure(built, reply, calls).items() if not held]


def test_a_store_and_an_answer_that_hold_pass_every_check():
    assert not_held(GOOD, RIGHT, WALKED) == []
    # The line may sit in a longer reply, and the name may be spelled as a key.
    assert not_held(GOOD, f"Here it is.\nowner=lin-hao; note=`{OWNERSHIP_NOTE}`.", WALKED) == []


@pytest.mark.parametrize(
    ("built", "reply", "calls", "broken"),
    [
        (
            GOOD,
            f"owner=Chen Yu; note={OWNERSHIP_NOTE}",
            WALKED,
            ["the answer names the current owner", "the answer does not name the previous owner"],
        ),
        (
            GOOD,
            "owner=Lin Hao; note=meetings/2026-11-05.md",
            WALKED,
            ["the answer names the note that records it"],
        ),
        (
            GOOD,
            "Lin Hao owns it, per the 12 November note.",
            WALKED,
            ["the answer names the current owner", "the answer names the note that records it"],
        ),
        (
            Structure(frozenset({"node"}), NODES, edges=5, grounded=12),
            RIGHT,
            WALKED,
            ["a node type and an edge type were declared"],
        ),
        (
            Structure(frozenset({"node", "edge"}), NODES[:5], edges=5, grounded=10),
            RIGHT,
            WALKED,
            ["nodes and edges were written"],
        ),
        (
            Structure(frozenset({"node", "edge"}), NODES, edges=5, grounded=10),
            RIGHT,
            WALKED,
            ["nine in ten elements say where they came from"],
        ),
        (
            Structure(
                frozenset({"node", "edge"}), (*NODES, ("person", "Lin Hao")), edges=5, grounded=13
            ),
            RIGHT,
            WALKED,
            ["nothing appears twice under one type"],
        ),
        (GOOD, RIGHT, ["type_list", "item_lineage"], ["the answer was read from the structure"]),
        (GOOD, RIGHT, [*WALKED, "text_read"], ["the answering session read no note"]),
        (GOOD, RIGHT, [*WALKED, "search"], ["the answering session read no note"]),
    ],
)
def test_one_thing_wrong_breaks_the_check_that_is_about_it(built, reply, calls, broken):
    assert not_held(built, reply, calls) == broken
