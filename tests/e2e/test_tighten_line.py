"""The tenth run's tightening on a real daemon.

C18: making task.owner required is answered as a tightening and opens a
changeset; its dry run names how many tasks lack an owner, a few of them,
the types it judged and what would be rebuilt, and writes nothing; its
activation is rejected with the violations in buckets while tasks lack an
owner, and goes through once they have one; after it, a task without an
owner is refused; and the versions written before the change still read,
each with the schema version it was judged against.
"""

from __future__ import annotations

import pytest
from test_domain_line import DomainDaemon, owner_of


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def task_type(owner_required: bool) -> dict:
    return {
        "kind": "node",
        "name": "task",
        "fields": [
            {"name": "title", "value": "text"},
            {"name": "owner", "value": "text", "required": owner_required},
        ],
    }


def task(key: str, owner: str | None = None) -> dict:
    fields = [{"name": "title", "type": "text", "value": key}]
    if owner is not None:
        fields.append({"name": "owner", "type": "text", "value": owner})
    return {"type": "task", "key": key, "fields": fields}


def write(client, *nodes: dict) -> dict:
    return client.call("graph_write", {"nodes": list(nodes)})


def head(client) -> int:
    return client.call("type_list", {})["position"]


def test_making_a_field_required_waits_until_what_stands_has_it(home):
    """C18 through model_change, graph_write and node_read."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        relaxed = owner.call("model_change", {"types": [task_type(False)], "apply": "if_relaxing"})
        assert relaxed["outcome"] == "activated", relaxed
        before = write(owner, task("a"), task("b"), task("c", owner="ren"))
        assert before["outcome"] == "applied", before
        old_version = owner.call("node_read", {"node": {"type": "task", "key": "a"}})["item"]

        proposed = owner.call("model_change", {"types": [task_type(True)]})
        assert proposed["outcome"] == "proposed", proposed
        assert proposed["classification"]["class"] == "tightening", proposed
        assert [cause["element"] for cause in proposed["classification"]["causes"]] == [
            "task.owner"
        ], proposed
        changeset = proposed["changeset"]

        at = head(owner)
        ran = owner.call("model_change", {"action": "dry_run", "changeset": changeset})
        report = ran["report"]
        assert (report["checked"], report["nonconforming"], report["partial"]) == (3, 2, False), (
            report
        )
        assert report["judged"] == ["task"] and report["rebuild"] == [], report
        bucket = report["buckets"][0]
        assert (bucket["rule"], bucket["count"]) == ("field_missing", 2), bucket
        named = sorted(sample["details"]["key"] for sample in bucket["samples"])
        assert named == ["a", "b"], bucket
        assert head(owner) == at, "a dry run writes nothing"

        rejected = owner.call("model_change", {"action": "activate", "changeset": changeset})
        assert (rejected["outcome"], rejected["status"]) == ("rejected", "open"), rejected
        assert rejected["buckets"][0]["count"] == 2 and rejected["violations_total"] == 2, rejected

        assert write(owner, task("a", owner="ada"), task("b", owner="bo"))["outcome"] == "applied"
        activated = owner.call("model_change", {"action": "activate", "changeset": changeset})
        assert activated["outcome"] == "activated", activated

        missing = write(owner, task("d"))
        assert missing["outcome"] == "rejected", missing
        assert missing["violations"][0]["code"] == "field_missing", missing

        then = owner.call(
            "node_read",
            {"node": {"id": old_version["item_id"]}, "version": old_version["version"]},
        )
        assert then["outcome"] == "served", then
        kept = then["item"]
        assert kept["schema_version"] == old_version["schema_version"], (kept, old_version)
        assert [field["name"] for field in kept["fields"]] == ["title"], kept
        assert activated["schema_version"] > kept["schema_version"], (activated, kept)
        after = write(owner, task("e", owner="eve"))
        assert after["outcome"] == "applied", after
        written = owner.call("node_read", {"node": {"type": "task", "key": "e"}})["item"]
        assert written["schema_version"] == activated["schema_version"], written
    finally:
        daemon.stop()
