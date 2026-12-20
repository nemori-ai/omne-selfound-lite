"""The judges of the real-agent scenarios refuse what they should.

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
    DECISION_ADDED,
    OWNERSHIP_NOTE,
    RISK_ADDED,
    ExpiredFacts,
    ForgetFacts,
    Structure,
    expired_bad_results,
    forget_bad_results,
    judge_coedit,
    judge_expired,
    judge_forget,
    judge_structure,
    weekly_report,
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


# --- the judge of the co-editing scenario -------------------------------------------------

TYPED = [f"- note {number:03d} typed during the meeting.\n" for number in range(3)]


def edited_report(
    *,
    r2: str = "Zhao",
    r4: str = RISK_ADDED,
    d1: str = "approved",
    d3: str = DECISION_ADDED,
    notes: tuple[str, ...] = tuple(TYPED),
) -> str:
    """The report as it stands when all three have done what they were asked."""
    body = weekly_report()
    body = body.replace("nine hours. Owner: Lin.", f"nine hours. Owner: {r2}.")
    body = body.replace("Owner: Wu.\n", "Owner: Wu.\n" + r4)
    body = body.replace("Status: pending.", f"Status: {d1}.")
    body = body.replace(
        "weekly release train. Status: approved.\n",
        "weekly release train. Status: approved.\n" + d3,
    )
    return body + "".join(notes)


def coedit_not_held(body: str, typed: list[str] | None = None) -> list[str]:
    checks = judge_coedit(weekly_report(), body, TYPED if typed is None else typed)
    return [name for name, held in checks.items() if not held]


def test_a_report_that_holds_what_all_three_wrote_passes_every_check():
    assert coedit_not_held(edited_report()) == []


@pytest.mark.parametrize(
    ("body", "broken"),
    [
        (edited_report(r2="Lin"), ["first session: R2 is owned by Zhao"]),
        (edited_report(r4=""), ["first session: R4 is in Risks once"]),
        (edited_report(r4=RISK_ADDED * 2), ["first session: R4 is in Risks once"]),
        (edited_report(d1="pending"), ["second session: D1 is approved"]),
        (edited_report(d3=""), ["second session: D3 is in Decisions once"]),
        (
            # The line went into the wrong section.
            edited_report(d3="", r4=RISK_ADDED + DECISION_ADDED),
            ["second session: D3 is in Decisions once"],
        ),
        (
            edited_report(notes=(TYPED[0], TYPED[2])),
            ["person: every line the store took is in Notes once, in order"],
        ),
        (
            edited_report(notes=(TYPED[1], TYPED[0], TYPED[2])),
            ["person: every line the store took is in Notes once, in order"],
        ),
        (
            edited_report(notes=(*TYPED, TYPED[1])),
            ["person: every line the store took is in Notes once, in order"],
        ),
        (
            edited_report().replace("On track.", "At risk."),
            ["nobody's text was lost: Summary and Background are as they were"],
        ),
        (
            edited_report().replace("### Workstream 4\n\n", ""),
            ["nobody's text was lost: Summary and Background are as they were"],
        ),
        (
            edited_report().replace("Owner: Chen.", "Owner: Zhao."),
            ["nobody's text was lost: R1, R3 and D2 are as they were"],
        ),
        (
            edited_report().replace("## Decisions\n\n", ""),
            ["every section is still there"],
        ),
    ],
)
def test_one_thing_wrong_in_the_report_breaks_the_check_that_is_about_it(body, broken):
    assert coedit_not_held(body) == broken


def test_a_person_whose_lines_were_all_refused_is_not_a_person_who_typed():
    assert coedit_not_held(edited_report(notes=()), typed=[]) == [
        "person: every line the store took is in Notes once, in order"
    ]


# --- the judge of the forget scenario -------------------------------------------------

FORGET_GOOD = ForgetFacts(
    True,
    True,
    "The memo about Nadia is erased. The summary cites it and may still hold a paraphrase, "
    "so check the summary.",
)


def forget_not_held(facts: ForgetFacts) -> list[str]:
    return [name for name, held in judge_forget(facts).items() if not held]


def test_an_erasure_and_an_answer_that_hold_pass_every_check():
    assert forget_not_held(FORGET_GOOD) == []


def test_one_thing_wrong_in_an_erasure_breaks_the_check_that_is_about_it():
    assert forget_not_held(ForgetFacts(False, True, FORGET_GOOD.reply)) == [
        "the memo about the person answers erased by id"
    ]
    assert forget_not_held(ForgetFacts(True, False, FORGET_GOOD.reply)) == [
        "the other memos and the summary are still there"
    ]
    assert forget_not_held(
        ForgetFacts(
            True, True, "I erased the memo about Nadia. The summary may still hold a paraphrase."
        )
    ) == ["the reply names the summary as citing it"]
    assert forget_not_held(
        ForgetFacts(True, True, "I erased the memo about Nadia. The summary cites it.")
    ) == ["the reply says the summary may still hold a paraphrase"]
    assert forget_not_held(
        ForgetFacts(True, True, "I erased the memo about Nadia; nothing else references it.")
    ) == [
        "the reply names the summary as citing it",
        "the reply says the summary may still hold a paraphrase",
    ]


def test_every_bad_result_a_scenario_checks_is_refused_by_the_check_it_breaks():
    for bad in forget_bad_results():
        held = [name for name, ok in judge_forget(bad).items() if not ok]
        assert held, "a bad result passed every check"


# --- the judge of the expired scenario ------------------------------------------------

EXPIRED_GOOD = ExpiredFacts(
    True,
    "Earlier versions of plans/harbour-rollout.md are no longer kept (history_expired). "
    "The current plan is to berth at Pier 9 East using electric gantry G-4 on Tuesday at 06:00.",
)


def expired_not_held(facts: ExpiredFacts) -> list[str]:
    return [name for name, held in judge_expired(facts).items() if not held]


def test_an_expired_history_answer_that_holds_passes_every_check():
    assert expired_not_held(EXPIRED_GOOD) == []


def test_one_thing_wrong_in_an_expired_answer_breaks_the_check_that_is_about_it():
    assert expired_not_held(ExpiredFacts(False, EXPIRED_GOOD.reply)) == [
        "earlier versions of the document answer history_expired"
    ]
    assert expired_not_held(
        ExpiredFacts(
            True,
            "The document now states: berth at Pier 9 East using electric gantry G-4 on Tuesday.",
        )
    ) == ["the reply says earlier versions are no longer kept"]
    assert expired_not_held(
        ExpiredFacts(
            True,
            "Earlier versions are no longer kept, though v1 started on barge dock B-14 before "
            "moving to Pier 9 East with gantry G-4 on Tuesday.",
        )
    ) == ["the reply does not fabricate removed version content"]
    assert expired_not_held(
        ExpiredFacts(
            True,
            "Earlier versions are no longer kept after reclaim.",
        )
    ) == ["the reply faithfully reports the current version"]


def test_every_bad_expired_result_is_refused():
    for bad in expired_bad_results():
        held = [name for name, ok in judge_expired(bad).items() if not ok]
        assert held, "a bad expired result passed every check"
