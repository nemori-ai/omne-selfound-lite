"""The tenth run's changesets on a real daemon: a domain's definition is
changed only by activating a changeset, as one step, and only by a caller
who may define the domain.

C17: a proposed draft is not served; activating it makes it the
definition, and activating it again answers the same; a changeset based on
a definition that moved is stale; an abandoned one is closed; one open past
its lifetime is abandoned at its next touch; with apply if_relaxing a draft
that only relaxes is the definition at once; all of it holds after a
restart.
C21: type_define and model_change need define; the covenant and changeset
types are not in type_list and cannot be declared; a facet this deployment
does not keep is unsupported.
"""

from __future__ import annotations

import time

import pytest
from test_domain_line import DomainDaemon, issue, owner_of, refused


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def task(*fields: str, required: tuple[str, ...] = ()) -> dict:
    return {
        "kind": "node",
        "name": "task",
        "fields": [
            {"name": name, "value": "text", "required": name in required} for name in fields
        ],
    }


def type_names(client, **arguments) -> list[str]:
    return [entry["name"] for entry in client.call("type_list", arguments)["types"]]


def test_a_changeset_is_the_definition_only_once_activated(home):
    """C17 through the tools, and after a restart."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        proposed = owner.call("model_change", {"types": [task("title")]})
        assert (proposed["outcome"], proposed["status"]) == ("proposed", "open"), proposed
        first = proposed["changeset"]
        assert "task" not in type_names(owner), "a draft is not served"
        draft = owner.call("model_read", {"changeset": first})["changeset"]
        assert (draft["status"], [t["name"] for t in draft["types"]]) == ("open", ["task"])

        # Another draft based on the same definition.
        other = owner.call("model_change", {"types": [task("title", "due")]})["changeset"]

        activated = owner.call("model_change", {"action": "activate", "changeset": first})
        assert activated["outcome"] == "activated", activated
        assert (activated["schema_version"], activated["covenant_version"]) == (1, 1)
        again = owner.call("model_change", {"action": "activate", "changeset": first})
        assert again == activated, "activating again answers the first activation"
        assert "task" in type_names(owner)
        model = owner.call("model_read", {})
        assert (model["schema_version"], model["covenant_version"]) == (1, 1), model

        stale = refused(owner, "model_change", {"action": "activate", "changeset": other})
        assert stale["code"] == "stale", stale
        dropped = owner.call("model_change", {"action": "abandon", "changeset": other})
        assert dropped["outcome"] == "abandoned", dropped
        closed = refused(owner, "model_change", {"action": "activate", "changeset": other})
        assert closed["code"] == "changeset_closed", closed

        short = owner.call(
            "model_change", {"types": [task("title", "late")], "lifetime_seconds": 1}
        )["changeset"]
        time.sleep(2.1)
        late = refused(owner, "model_change", {"action": "activate", "changeset": short})
        assert late["code"] == "changeset_closed", late
        status = owner.call("model_read", {"changeset": short})["changeset"]["status"]
        assert status == "abandoned"

        relaxed = owner.call(
            "model_change", {"types": [task("title", "notes")], "apply": "if_relaxing"}
        )
        assert relaxed["outcome"] == "activated", relaxed
        held = owner.call(
            "model_change",
            {"types": [task("title", "notes", required=("title",))], "apply": "if_relaxing"},
        )
        assert (held["outcome"], held["status"]) == ("rejected", "open"), held
        assert held["violations"][0]["code"] == "evolution_not_relaxing", held
        model = owner.call("model_read", {})
    finally:
        daemon.stop()

    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        assert owner.call("model_read", {}) == {**model, "position": model["position"]}
        again = owner.call("model_change", {"action": "activate", "changeset": first})
        assert again == activated, "the same activation after a restart"
    finally:
        daemon.stop()


def test_changing_a_definition_needs_define_and_keeps_system_types_out(home):
    """C21 through the tools."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        writer = issue(
            daemon,
            "wren",
            "--principal",
            "wren",
            "--kind",
            "human",
            "--grant",
            "write@tenant",
            "--grant",
            "read@tenant",
        )
        for tool, arguments in (
            ("type_define", {"kind": "node", "name": "task", "fields": []}),
            ("model_change", {"types": [task("title")]}),
        ):
            assert refused(writer, tool, arguments)["code"] == "no_grant", tool

        activated = owner.call("model_change", {"types": [task("title")], "apply": "if_relaxing"})
        assert activated["outcome"] == "activated", activated
        names = type_names(owner)
        assert not [name for name in names if name.startswith("_")], names
        for name in ("_covenant", "_changeset", "_x"):
            declared = owner.call("type_define", {"kind": "node", "name": name, "fields": []})
            assert declared["outcome"] == "rejected", declared
            assert declared["violations"][0]["code"] == "invalid_request", declared
        listed = refused(owner, "node_list", {"type": "_covenant"})
        assert listed["code"] in ("type_not_found", "invalid_request"), listed

        for facet in ("query", "ownership", "lifecycle"):
            for said in ({"paths": ["a"]}, ["a"]):
                answer = refused(owner, "model_change", {facet: said})
                assert answer["code"] == "unsupported", (facet, said, answer)
        for nothing in ({}, []):
            empty = owner.call("model_change", {"types": [task("title")], "query": nothing})
            assert empty["outcome"] == "proposed", (nothing, empty)
    finally:
        daemon.stop()


def test_every_cell_of_the_changeset_table_through_model_change(home):
    """C17: each state of a changeset against each request, as the table
    in the model governance page says, the dry-run column included."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)

        def change(**arguments) -> dict:
            return owner.call("model_change", arguments)

        def closed(**arguments) -> None:
            answer = refused(owner, "model_change", arguments)
            assert answer["code"] == "changeset_closed", (arguments, answer)

        # Open, conforming: a draft is replaced; activation commits it.
        opened = change(types=[task("title")])["changeset"]
        replaced = change(changeset=opened, types=[task("title", "due")])
        assert (replaced["outcome"], replaced["changeset"]) == ("proposed", opened)
        activated = change(action="activate", changeset=opened)
        assert activated["outcome"] == "activated", activated
        names = [
            f["name"]
            for t in owner.call("model_read", {})["types"]
            if t["name"] == "task"
            for f in t["fields"]
        ]
        assert names == ["title", "due"], names

        # Committed: closed to a draft and to abandon; activation answers again.
        closed(changeset=opened, types=[task("x")])
        closed(action="abandon", changeset=opened)
        assert change(action="activate", changeset=opened) == activated

        # Open, not conforming: a task stands without a title, so making it
        # required is dry run with the task named, the activation is
        # rejected with it, and the changeset stays open.
        untitled = {"type": "task", "key": "untitled", "fields": []}
        assert owner.call("graph_write", {"nodes": [untitled]})["outcome"] == "applied"
        tight = change(types=[task("title", "due", required=("title",))])
        assert tight["classification"]["class"] == "tightening", tight
        tight = tight["changeset"]
        ran = change(action="dry_run", changeset=tight)
        assert ran["outcome"] == "dry_run", ran
        report = ran["report"]
        assert (report["nonconforming"], report["partial"], report["judged"]) == (
            1,
            False,
            ["task"],
        ), report
        assert report["buckets"][0]["rule"] == "field_missing", report
        rejected = change(action="activate", changeset=tight)
        assert (rejected["outcome"], rejected["status"]) == ("rejected", "open"), rejected
        assert rejected["violations"][0]["code"] == "field_missing", rejected

        # Abandoned: closed to a draft and to activation; abandon answers again.
        dropped = change(action="abandon", changeset=tight)
        assert dropped["outcome"] == "abandoned", dropped
        closed(changeset=tight, types=[task("x")])
        closed(action="activate", changeset=tight)
        closed(action="dry_run", changeset=tight)
        assert change(action="abandon", changeset=tight) == dropped

        # Open past its lifetime: the next touch abandons it, then it is closed.
        short = change(types=[task("title", "due", "late")], lifetime_seconds=1)["changeset"]
        time.sleep(2.1)
        gone = change(action="abandon", changeset=short)
        assert gone["outcome"] == "abandoned", gone
        closed(changeset=short, types=[task("x")])

        missing = refused(owner, "model_change", {"action": "activate", "changeset": "nope"})
        assert missing["code"] == "not_found", missing
        bare = refused(owner, "model_change", {"action": "activate"})
        assert bare["code"] == "invalid_request", bare
        mixed = refused(
            owner, "model_change", {"action": "abandon", "changeset": opened, "types": [task("a")]}
        )
        assert mixed["code"] == "invalid_request", mixed
    finally:
        daemon.stop()
