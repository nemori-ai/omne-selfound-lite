"""The tenth run's guards on a real daemon: a domain's rules about the
values of its nodes, kept through model_change and judged on every write.

C14: a guard that does not compile, reads a name it is not given or calls
something that is not in the standard library is refused by name; a literal
true or false is reported degenerate and any other guard undecided;
activating a guard that a stored node breaks is rejected with the violation;
once activated, a write that breaks it is rejected with layer 2, the guard's
name, its severity and its aggregation key, and one that keeps it lands; a
warning lands and is told on the receipt; a guard past its budget is
refused as guard.budget and the next write goes through; all of it holds
after a restart.
"""

from __future__ import annotations

import pytest
from test_domain_line import DomainDaemon, owner_of, refused

DONE_AFTER_START = "!has(self.done_at) || self.done_at >= self.started_at"
TASK = {
    "kind": "node",
    "name": "task",
    "fields": [
        {"name": "title", "value": "text"},
        {"name": "started_at", "value": "time"},
        {"name": "done_at", "value": "time"},
    ],
}


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


def guard(name: str, program: str, **more) -> dict:
    return {"kind": "guard", "name": name, "on_type": "task", "program": program, **more}


def times(started: str, done: str) -> list[dict]:
    return [
        {"name": "started_at", "type": "time", "value": started},
        {"name": "done_at", "type": "time", "value": done},
    ]


EARLY = times("2026-12-14T10:00:00Z", "2026-12-14T09:00:00Z")
LATE = times("2026-12-14T09:00:00Z", "2026-12-14T10:00:00Z")


def put(client, key: str, fields: list[dict]) -> dict:
    return client.call("graph_write", {"nodes": [{"type": "task", "key": key, "fields": fields}]})


def change(client, *constraints: dict) -> dict:
    """Propose a draft and activate it: a guard or a shape tightens, so it
    is not applied at once."""
    proposed = client.call("model_change", {"types": [TASK], "constraints": list(constraints)})
    if proposed["outcome"] != "proposed":
        return proposed
    return client.call("model_change", {"action": "activate", "changeset": proposed["changeset"]})


def test_a_guard_judges_every_write_once_activated(home):
    """C14 through the tools, and after a restart."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        assert change(owner)["outcome"] == "activated"

        broken = refused(
            owner,
            "model_change",
            {
                "types": [TASK],
                "constraints": [
                    guard("syntax", "self.title +"),
                    guard("stranger", "other.title == 'x'"),
                    guard("clock", "now() > self.started_at"),
                ],
            },
        )
        assert broken["code"] == "invalid_request", broken
        for named in ("guard.compile", "guard.variable", "guard.function"):
            assert named in broken["message"], (named, broken)

        proposed = owner.call(
            "model_change",
            {
                "types": [TASK],
                "constraints": [
                    guard("always", "true"),
                    guard("never", "false"),
                    guard("done_after_start", DONE_AFTER_START),
                ],
            },
        )
        liveness = {check["guard"]: check["liveness"] for check in proposed["checks"]}
        assert liveness == {
            "always": "always_accepts",
            "never": "always_rejects",
            "done_after_start": "undecided",
        }, proposed
        owner.call("model_change", {"action": "abandon", "changeset": proposed["changeset"]})

        assert put(owner, "t1", EARLY)["outcome"] == "applied"
        stands = change(owner, guard("done_after_start", DONE_AFTER_START))
        assert stands["outcome"] == "rejected", stands
        assert stands["violations"][0]["details"]["key"] == "t1", stands
        assert put(owner, "t1", LATE)["outcome"] == "applied"
        assert change(owner, guard("done_after_start", DONE_AFTER_START))["outcome"] == "activated"

        refusal = put(owner, "t2", EARLY)
        assert refusal["outcome"] == "rejected", refusal
        violation = refusal["violations"][0]
        assert (
            violation["code"],
            violation["layer"],
            violation["rule"],
            violation["severity"],
            violation["aggregation_key"],
        ) == (
            "constraint_violated",
            2,
            "done_after_start",
            "error",
            "done_after_start @ task",
        ), violation
        assert put(owner, "t2", LATE)["outcome"] == "applied"
    finally:
        daemon.stop()

    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        assert put(owner, "t3", EARLY)["outcome"] == "rejected", "the guard after a restart"
        read = owner.call("model_read", {})
        assert [c["name"] for c in read["constraints"]] == ["done_after_start"], read
    finally:
        daemon.stop()


def test_a_warning_lands_and_a_guard_past_its_budget_is_answered(home):
    """C14: the writer is not held by a guard; a warning is told on the receipt."""
    daemon = DomainDaemon(home)
    try:
        owner = owner_of(daemon)
        ten = "[1,2,3,4,5,6,7,8,9,10]"
        heavy = guard("heavy", f"{ten}.all(a, {ten}.all(b, {ten}.all(c, has(self.title))))")
        assert change(owner, heavy)["outcome"] == "activated"
        refusal = put(owner, "t1", [{"name": "title", "type": "text", "value": "x"}])
        assert refusal["violations"][0]["rule"] == "guard.budget", refusal
        assert change(owner)["outcome"] == "activated"
        titled = [*LATE, {"name": "title", "type": "text", "value": "x"}]
        assert put(owner, "t1", titled)["outcome"] == "applied"
        # What stands is judged the same way when the guard is activated.
        again = change(owner, heavy)
        assert again["outcome"] == "rejected", again
        assert again["violations"][0]["rule"] == "guard.budget", again

        warned = guard("titled", "has(self.title)", severity="warning")
        assert change(owner, warned)["outcome"] == "activated"
        written = put(owner, "t2", LATE)
        assert written["outcome"] == "applied", written
        warnings = written["receipt"]["warnings"]
        assert len(warnings) == 1 and "titled" in warnings[0]["message"], written
    finally:
        daemon.stop()
