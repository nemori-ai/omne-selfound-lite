"""The tenth run's knowledge policy on a real daemon.

C20: each row of the declaration table is answered through model_change as
it says, a promise this deployment cannot keep refused by name; for each
facet the most specific rule holds, a prefix over a type over the domain,
and model_read gives the policy at an address with the layer each facet
comes from; two rules for one target that disagree are policy_conflict;
under a prefix whose history is immutable a text is not overwritten,
edited, moved away or deleted, and is appended to; elsewhere nothing
changes; all of it holds after a restart.
"""

from __future__ import annotations

import pytest
from test_domain_line import DomainDaemon, owner_of, refused


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


TASK = {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}

ROWS = [
    ("history latest", [{"layer": "domain", "history": "latest"}], None),
    ("history immutable", [{"layer": "prefix", "target": "law/", "history": "immutable"}], None),
    ("attributes latest only", [{"layer": "domain", "attributes": "latest_only"}], "unsupported"),
    ("lineage audit", [{"layer": "domain", "lineage": "audit"}], None),
    ("lineage full over versions", [{"layer": "domain", "lineage": "full"}], None),
    (
        "lineage full over latest",
        [{"layer": "domain", "lineage": "full", "history": "latest"}],
        "lineage_needs_history",
    ),
    (
        "retention legal hold",
        [{"layer": "domain", "retention": {"kind": "legal_hold", "basis": "case 12"}}],
        None,
    ),
    (
        # Exception 6: with the second integration both log backends declare
        # a baseline, so a domain may keep by period.
        "retention period",
        [{"layer": "domain", "retention": {"kind": "period", "days": 30}}],
        None,
    ),
    (
        # Exception 6: after the first integration, a domain may declare
        # erasure on request; every backend of this composition purges.
        "erasure on request",
        [{"layer": "domain", "retention": {"kind": "on_request"}}],
        None,
    ),
    ("as of unsupported", [{"layer": "domain", "as_of": {"kind": "unsupported"}}], None),
    (
        "as of past what is kept",
        [
            {
                "layer": "domain",
                "retention": {"kind": "period", "days": 7},
                "as_of": {"kind": "window", "days": 30},
            }
        ],
        "as_of_exceeds_retention",
    ),
    (
        "two rules for one target",
        [
            {"layer": "prefix", "target": "a/", "history": "immutable"},
            {"layer": "prefix", "target": "a/", "history": "latest"},
        ],
        "policy_conflict",
    ),
]


def propose(client, rules: list[dict]):
    return client.call_raw("model_change", {"types": [TASK], "policy": {"rules": rules}})


def test_each_promise_is_kept_or_refused_by_name(home):
    """C20: the declaration table through model_change."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        for row, rules, code in ROWS:
            is_error, answer = propose(owner, rules)
            if code is None:
                assert not is_error and answer["outcome"] == "proposed", (row, answer)
            else:
                assert is_error and answer["code"] == code, (row, answer)
    finally:
        daemon.stop()


def text(client, path: str, body: str) -> dict:
    return client.call("text_write", {"path": path, "body": body})


def test_an_immutable_prefix_takes_appends_and_refuses_the_rest(home):
    """C20: three layers through model_read, and the write a promise refuses."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        kept = text(owner, "law/a.md", "Article one.")
        assert kept["outcome"] == "applied", kept
        assert text(owner, "notes/a.md", "a note")["outcome"] == "applied"
        rules = [
            {"layer": "domain", "lineage": "audit"},
            {"layer": "type", "target": "text", "history": "versioned"},
            {"layer": "prefix", "target": "law/", "history": "immutable"},
            {"layer": "prefix", "target": "law/drafts/", "history": "versioned"},
        ]
        proposed = owner.call("model_change", {"types": [TASK], "policy": {"rules": rules}})
        assert proposed["outcome"] == "proposed", proposed
        activated = owner.call(
            "model_change", {"action": "activate", "changeset": proposed["changeset"]}
        )
        assert activated["outcome"] == "activated", activated

        def at(path: str) -> dict:
            return owner.call("model_read", {"effective": {"type": "text", "path": path}})[
                "effective"
            ]

        law = at("law/a.md")
        assert (law["history"], law["history_from"]) == (
            "immutable",
            {"layer": "prefix", "target": "law/"},
        ), law
        assert (law["lineage"], law["lineage_from"]) == ("audit", {"layer": "domain"}), law
        assert law["retention_from"] == {"layer": "default"}, law
        drafts = at("law/drafts/b.md")
        assert drafts["history_from"] == {"layer": "prefix", "target": "law/drafts/"}, drafts
        notes = at("notes/a.md")
        assert notes["history_from"] == {"layer": "type", "target": "text"}, notes

        item = {"item_id": kept["receipt"]["item_id"]}
        for tool, arguments in (
            ("text_write", {"path": "law/a.md", "body": "Rewritten."}),
            ("item_move", {"from": "law/a.md", "to": "elsewhere.md"}),
            ("item_delete", {"path": "law/a.md"}),
            (
                "text_edit",
                {
                    **item,
                    "based_on": 1,
                    "edits": [{"range": {"start": 0, "end": 7}, "new_text": "X"}],
                },
            ),
        ):
            answer = owner.call(tool, arguments)
            assert answer["outcome"] == "rejected", (tool, answer)
            assert answer["violations"][0]["code"] == "immutable_value", (tool, answer)
        appended = owner.call("text_append", {"path": "law/a.md", "addition": " Corrected."})
        assert appended["outcome"] == "applied", appended
        assert text(owner, "law/drafts/b.md", "draft")["outcome"] == "applied"
        assert text(owner, "law/drafts/b.md", "redrafted")["outcome"] == "applied"
        assert text(owner, "notes/a.md", "a better note")["outcome"] == "applied"
    finally:
        daemon.stop()

    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        again = text(owner, "law/a.md", "Rewritten after a restart.")
        assert again["outcome"] == "rejected", again
        assert again["violations"][0]["code"] == "immutable_value", again
        body = owner.call("text_read", {"path": "law/a.md"})["item"]["body"]
        assert body == "Article one. Corrected.", body
    finally:
        daemon.stop()


def test_a_policy_for_a_type_that_is_not_declared_is_refused(home):
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        answer = refused(
            owner,
            "model_change",
            {"policy": {"rules": [{"layer": "type", "target": "ghost", "history": "latest"}]}},
        )
        assert answer["code"] == "invalid_request" and "ghost" in answer["message"], answer
    finally:
        daemon.stop()
