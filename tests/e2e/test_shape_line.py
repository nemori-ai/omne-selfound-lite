"""The tenth run's shapes and buckets on a real daemon.

C15: a shape is kept through model_change and judged on every new edge:
one that closes a cycle is rejected with layer 3, the rule, its severity
and its aggregation key; a shape that cannot hold is refused by name;
activating a shape the standing edges break is rejected; an upper bound
declared as a warning lets the write through and is told once on the
receipt; all of it holds after a restart.
C16: a graph_write of 150 elements that break two rules is rejected with
two buckets, errors first and the larger first, each with its rule, layer,
severity, aggregation key, count and at most three samples; the counts add
up to violations_total, and violations gives the first 50 flat.
"""

from __future__ import annotations

import pytest
from test_domain_line import DomainDaemon, owner_of, refused

TASK = {"kind": "node", "name": "task", "fields": [{"name": "title", "value": "text"}]}
DEPENDS_ON = {"kind": "edge", "name": "depends_on", "from": ["task"], "to": ["task"]}


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def shape(name: str, **properties) -> dict:
    return {"kind": "shape", "name": name, "edge_type": "depends_on", **properties}


def change(client, *constraints: dict) -> dict:
    """Propose a draft and activate it: a guard or a shape tightens, so it
    is not applied at once."""
    proposed = client.call(
        "model_change", {"types": [TASK, DEPENDS_ON], "constraints": list(constraints)}
    )
    if proposed["outcome"] != "proposed":
        return proposed
    return client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})


def task(key: str, titled: bool = True) -> dict:
    fields = [{"name": "title", "type": "text", "value": key}] if titled else []
    return {"type": "task", "key": key, "fields": fields}


def depends(start: str, end: str) -> dict:
    return {
        "type": "depends_on",
        "from": {"type": "task", "key": start},
        "to": {"type": "task", "key": end},
        "fields": [],
    }


def write(client, nodes=(), edges=()) -> dict:
    return client.call("graph_write", {"nodes": list(nodes), "edges": list(edges)})


def head(client) -> int:
    return client.call("type_list", {})["position"]


def test_a_shape_judges_every_new_edge_once_activated(home):
    """C15 through the tools, and after a restart."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        assert change(owner)["outcome"] == "activated"
        assert write(owner, [task(key) for key in "abcd"])["outcome"] == "applied"
        assert write(owner, edges=[depends("a", "b"), depends("a", "c")])["outcome"] == "applied"

        # A shape that cannot hold is refused by name.
        cannot = refused(
            owner, "model_change", {"types": [TASK, DEPENDS_ON], "constraints": [shape("nothing")]}
        )
        assert cannot["code"] == "invalid_request" and "shape.empty" in cannot["message"], cannot
        # The standing edges break the shape: the activation is rejected.
        rejected = change(owner, shape("one_parent", functional=True))
        assert rejected["outcome"] == "rejected", rejected
        assert rejected["violations"][0]["rule"] == "topology.functional", rejected
        assert rejected["buckets"][0]["count"] == 1, rejected

        activated = change(owner, shape("no_loops", acyclic=True))
        assert activated["outcome"] == "activated", activated
        listed = owner.call("model_read", {})["constraints"]
        assert [(entry["kind"], entry["name"]) for entry in listed] == [("shape", "no_loops")]
        assert write(owner, edges=[depends("b", "c")])["outcome"] == "applied"
        cycle = write(owner, edges=[depends("c", "a")])
        assert cycle["outcome"] == "rejected", cycle
        violation = cycle["violations"][0]
        assert (
            violation["layer"],
            violation["rule"],
            violation["severity"],
            violation["aggregation_key"],
        ) == (3, "topology.acyclic", "error", "topology.acyclic @ depends_on"), violation
        assert cycle["violations_total"] == 1 and len(cycle["buckets"]) == 1, cycle
    finally:
        daemon.stop()

    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        again = write(owner, edges=[depends("c", "a")])
        assert again["outcome"] == "rejected", again
        assert again["violations"][0]["rule"] == "topology.acyclic", again
    finally:
        daemon.stop()


def test_a_warning_bound_lets_the_write_through_and_is_told_once(home):
    """C15: an upper bound as a warning, told once for three edges."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        assert (
            change(owner, shape("busy", **{"in": {"max": 1}, "severity": "warning"}))["outcome"]
            == "activated"
        )
        assert write(owner, [task(key) for key in ["hub", "a", "b", "c", "d"]])["outcome"] == (
            "applied"
        )
        written = write(owner, edges=[depends(start, "hub") for start in ("a", "b", "c", "d")])
        assert written["outcome"] == "applied", written
        warnings = written["receipt"]["warnings"]
        assert len(warnings) == 1, warnings
        assert "topology.in_degree" in warnings[0]["message"], warnings
        assert "3 writes" in warnings[0]["message"], warnings
    finally:
        daemon.stop()


def test_a_rejection_of_150_violations_comes_in_two_buckets(home):
    """C16: two rules broken by 150 elements of one graph_write."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        titled = {
            "kind": "guard",
            "name": "titled",
            "on_type": "task",
            "program": "has(self.title)",
        }
        assert change(owner, titled, shape("one_parent", functional=True))["outcome"] == (
            "activated"
        )
        standing = [task("s")] + [task(f"t{index}") for index in range(51)]
        assert write(owner, standing)["outcome"] == "applied"
        before = head(owner)
        result = write(
            owner,
            nodes=[task(f"n{index}", titled=False) for index in range(100)],
            edges=[depends("s", f"t{index}") for index in range(51)],
        )
        assert result["outcome"] == "rejected", result
        assert result["violations_total"] == 150, result["violations_total"]
        assert len(result["violations"]) == 50
        summary = [
            (
                bucket["rule"],
                bucket["layer"],
                bucket["severity"],
                bucket["aggregation_key"],
                bucket["count"],
                len(bucket["samples"]),
            )
            for bucket in result["buckets"]
        ]
        assert summary == [
            ("titled", 2, "error", "titled @ task", 100, 3),
            ("topology.functional", 3, "error", "topology.functional @ depends_on", 50, 3),
        ], summary
        assert sum(bucket["count"] for bucket in result["buckets"]) == result["violations_total"]
        assert head(owner) == before, "nothing of a rejected batch is written"
    finally:
        daemon.stop()
