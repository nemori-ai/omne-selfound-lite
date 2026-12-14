"""The ninth run's grants on a real daemon: given and taken back through
access_grant, judged in commit order, and recorded with who acted for whom.

C5: a prefix shared with another identity is readable by it there and not
elsewhere; taken back, a read that waits for the revocation's position is
refused; sharing never gives more than the giver holds; giving a grant that
stands and taking back one that does not are unchanged; a grant from the
identity file is not taken back; access_list marks it initial.
C7: an agent acting for a person writes only where both may, and the log,
item_history and changes say who acted, as what, and for whom; the log
line is format 4.
"""

from __future__ import annotations

import json
import pathlib

import pytest
from support import Mcp
from test_identity_line import HANDSHAKE, HomeDaemon, eventually, post


@pytest.fixture()
def home_daemon(tmp_path):
    daemon = HomeDaemon(tmp_path / "home")
    yield daemon
    if daemon.process.poll() is None:
        daemon.stop()


def issue(daemon: HomeDaemon, name: str, *flags: str) -> Mcp:
    issued = daemon.run("identity", "issue", "--name", name, "--tenant", "default", *flags)
    assert issued.returncode == 0, issued.stderr
    secret = issued.stdout.strip()
    assert eventually(lambda: post(daemon.address, "/mcp", HANDSHAKE, secret)[0] == 200)
    return Mcp(daemon.address, secret)


def prefix(at: str) -> dict:
    return {"kind": "prefix", "domain": "default", "prefix": at}


def refused(client: Mcp, tool: str, arguments: dict) -> dict:
    is_error, payload = client.call_raw(tool, arguments)
    assert is_error, f"{tool} was not refused: {payload}"
    return payload


def test_a_shared_prefix_is_readable_there_until_it_is_taken_back(home_daemon):
    """C5 through the tools."""
    owner = Mcp(home_daemon.address, home_daemon.run("token").stdout.strip())
    bob = issue(home_daemon, "bob", "--principal", "bob", "--kind", "human")
    for at in ("projects/alpha/a.md", "projects/beta/b.md"):
        assert (
            owner.call("text_write", {"path": at, "body": f"text of {at}"})["outcome"] == "applied"
        )

    read_alpha = {
        "action": "grant",
        "holder": {"kind": "principal", "name": "bob"},
        "scope": prefix("projects/alpha/"),
        "verb": "read",
    }
    given = owner.call("access_grant", read_alpha)
    assert given["outcome"] == "applied", given
    assert owner.call("access_grant", read_alpha)["outcome"] == "unchanged"

    assert bob.call("text_read", {"path": "projects/alpha/a.md"})["outcome"] == "served"
    beta = refused(bob, "text_read", {"path": "projects/beta/b.md"})
    assert beta["code"] == "no_grant", beta

    # bob holds read but not share: he cannot pass it on.
    passed_on = refused(
        bob, "access_grant", {**read_alpha, "holder": {"kind": "principal", "name": "carol"}}
    )
    assert "share" in passed_on["message"], passed_on

    taken = owner.call("access_grant", {**read_alpha, "action": "revoke"})
    assert taken["outcome"] == "applied", taken
    after = refused(
        bob, "text_read", {"path": "projects/alpha/a.md", "at_least": taken["position"]}
    )
    assert after["code"] == "no_grant", after
    assert owner.call("access_grant", {**read_alpha, "action": "revoke"})["outcome"] == "unchanged"

    # The owner's own grants come from the identity file: listed as initial,
    # not taken back here.
    mine = owner.call("access_list", {})
    assert mine["grants"] and all(grant["initial"] for grant in mine["grants"]), mine
    owner_read = {
        "action": "revoke",
        "holder": {"kind": "principal", "name": "owner"},
        "scope": {"kind": "tenant"},
        "verb": "read",
    }
    assert refused(owner, "access_grant", owner_read)["code"] == "invalid_request"


def test_an_agent_acting_for_a_person_writes_where_both_may(home_daemon):
    """C7 through the tools, down to the log line."""
    owner = Mcp(home_daemon.address, home_daemon.run("token").stdout.strip())
    helper = issue(
        home_daemon,
        "helper",
        "--principal",
        "helper",
        "--kind",
        "agent",
        "--on-behalf-of",
        "bob",
        "--grant",
        "write@tenant",
        "--grant",
        "read@tenant",
    )
    for verb in ("write", "read"):
        given = owner.call(
            "access_grant",
            {
                "action": "grant",
                "holder": {"kind": "principal", "name": "bob"},
                "scope": prefix("notes/"),
                "verb": verb,
            },
        )
        assert given["outcome"] == "applied", given

    written = helper.call("text_write", {"path": "notes/x.md", "body": "for bob"})
    assert written["outcome"] == "applied", written
    elsewhere = refused(helper, "text_write", {"path": "plans/y.md", "body": "not for bob"})
    assert elsewhere["code"] == "no_grant"
    assert "`bob`" in elsewhere["message"], elsewhere

    entry = owner.call("item_history", {"path": "notes/x.md"})["entries"][0]
    assert (entry["initiated_by"], entry["actor_kind"], entry.get("on_behalf_of")) == (
        "helper",
        "agent",
        "bob",
    )
    feed = owner.call("changes", {})
    mine = [change for change in feed["changes"] if change.get("path") == "notes/x.md"]
    assert mine and mine[-1]["by"] == {
        "subject": "helper",
        "kind": "agent",
        "on_behalf_of": "bob",
    }, mine

    log = pathlib.Path(home_daemon.env["ENGRAM_HOME"]) / "data" / "default" / "log.jsonl"
    lines = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines() if line]
    last = lines[-1]
    assert last["format"] == 4, last
    attribution = last["record"]["attribution"][0]
    assert (attribution["actor_kind"], attribution["on_behalf_of"]) == ("agent", "bob"), attribution
