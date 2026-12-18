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

import hashlib
import http.client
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

    # A grant and a boundary outside the scope asked for are not listed.
    carol_notes = {**read_alpha, "holder": {"kind": "principal", "name": "carol"}}
    carol_notes["scope"] = prefix("notes/")
    assert owner.call("access_grant", carol_notes)["outcome"] == "applied"
    for at in ("projects/alpha/secret/", "notes/x/"):
        bounded = owner.call("access_grant", {"action": "boundary_set", "scope": prefix(at)})
        assert bounded["outcome"] == "applied", bounded
    under = owner.call("access_list", {"scope": prefix("projects/")})
    assert [
        (grant["holder"], grant["scope"], grant["verb"], grant["initial"])
        for grant in under["grants"]
    ] == [({"kind": "principal", "name": "bob"}, prefix("projects/alpha/"), "read", False)]
    assert [boundary["prefix"] for boundary in under["boundaries"]] == ["projects/alpha/secret/"]
    assert refused(bob, "access_list", {"scope": prefix("projects/")})["code"] == "no_grant"

    taken = owner.call("access_grant", {**read_alpha, "action": "revoke"})
    assert taken["outcome"] == "applied", taken
    after = refused(
        bob, "text_read", {"path": "projects/alpha/a.md", "at_least": taken["position"]}
    )
    assert after["code"] == "no_grant", after
    assert owner.call("access_grant", {**read_alpha, "action": "revoke"})["outcome"] == "unchanged"
    # A listing waits for nothing at the head and refuses a position not reached.
    head = taken["position"]
    assert owner.call("access_list", {"at_least": head})["position"] == head
    behind = refused(owner, "access_list", {"at_least": head + 1000})
    assert behind["code"] == "not_caught_up", behind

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
    kept_there = refused(owner, "access_grant", owner_read)
    assert kept_there["code"] == "invalid_request", kept_there
    assert "identity file" in kept_there["message"], kept_there

    # A grant on a whole domain is given, listed and taken back the same way.
    whole = {**read_alpha, "scope": {"kind": "domain", "domain": "default"}}
    assert owner.call("access_grant", whole)["outcome"] == "applied"
    listed = owner.call("access_list", {"scope": {"kind": "domain", "domain": "default"}})
    assert {"kind": "domain", "domain": "default"} in [g["scope"] for g in listed["grants"]]
    assert bob.call("text_read", {"path": "projects/beta/b.md"})["outcome"] == "served"
    assert owner.call("access_grant", {**whole, "action": "revoke"})["outcome"] == "applied"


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
    # The refusal says where the agent may write for bob instead.
    assert elsewhere["message"].endswith("it may `write` under `default:notes/`"), elsewhere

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
    assert last["format"] == 5, last
    attribution = last["record"]["attribution"][0]
    assert (attribution["actor_kind"], attribution["on_behalf_of"]) == ("agent", "bob"), attribution


def test_a_boundary_stops_grants_from_above_and_a_group_grant_reaches_its_members(home_daemon):
    """C6: under a boundary a tenant-wide read reads nothing, a grant made
    under it still reads, and removing the boundary restores the rest; a
    grant to a group reaches its members and nobody else."""
    owner = Mcp(home_daemon.address, home_daemon.run("token").stdout.strip())
    reader = issue(
        home_daemon, "reader", "--principal", "reader", "--kind", "human", "--grant", "read@tenant"
    )
    member = issue(
        home_daemon, "member", "--principal", "dee", "--kind", "human", "--group", "team"
    )
    outsider = issue(
        home_daemon, "outsider", "--principal", "eve", "--kind", "human", "--group", "other"
    )
    for at in ("projects/secret/a.md", "projects/secret/inner/b.md", "projects/open.md"):
        assert owner.call("text_write", {"path": at, "body": at})["outcome"] == "applied"
    inner = owner.call(
        "access_grant",
        {
            "action": "grant",
            "holder": {"kind": "principal", "name": "reader"},
            "scope": prefix("projects/secret/inner/"),
            "verb": "read",
        },
    )
    assert inner["outcome"] == "applied", inner
    boundary = {"action": "boundary_set", "scope": prefix("projects/secret/")}
    # A boundary takes a prefix and nothing else: a holder or a verb alone
    # is refused, not ignored.
    for extra in ({"holder": {"kind": "principal", "name": "reader"}}, {"verb": "read"}):
        assert refused(owner, "access_grant", {**boundary, **extra})["code"] == "invalid_request"
    assert owner.call("access_grant", boundary)["outcome"] == "applied"

    assert refused(reader, "text_read", {"path": "projects/secret/a.md"})["code"] == "no_grant"
    assert reader.call("text_read", {"path": "projects/secret/inner/b.md"})["outcome"] == "served"
    assert reader.call("text_read", {"path": "projects/open.md"})["outcome"] == "served"
    listed = reader.call("item_list", {"prefix": "projects/"})
    assert [item["path"] for item in listed["items"]] == [
        "projects/open.md",
        "projects/secret/inner/b.md",
    ]
    assert listed["total"] == 2

    removed = owner.call("access_grant", {**boundary, "action": "boundary_remove"})
    assert removed["outcome"] == "applied", removed
    after = reader.call(
        "text_read", {"path": "projects/secret/a.md", "at_least": removed["position"]}
    )
    assert after["outcome"] == "served", after

    team = owner.call(
        "access_grant",
        {
            "action": "grant",
            "holder": {"kind": "group", "name": "team"},
            "scope": prefix("projects/"),
            "verb": "read",
        },
    )
    assert team["outcome"] == "applied", team
    assert member.call("text_read", {"path": "projects/open.md"})["outcome"] == "served"
    assert refused(outsider, "text_read", {"path": "projects/open.md"})["code"] == "no_grant"


def test_writes_are_judged_where_they_land_in_the_log(home_daemon):
    """C9: a write sent after the revocation's receipt is refused; by
    identifier, an item the writer cannot read is not found and one it can
    read but not write is no_grant; a move out of the write scope is
    no_grant."""
    owner = Mcp(home_daemon.address, home_daemon.run("token").stdout.strip())
    writer = issue(home_daemon, "writer", "--principal", "wren", "--kind", "human")
    hidden = owner.call("text_write", {"path": "plans/hidden.md", "body": "hidden"})["receipt"]
    shown = owner.call("text_write", {"path": "shared/shown.md", "body": "shown"})["receipt"]
    for scope, verb in (
        (prefix("notes/"), "write"),
        (prefix("notes/"), "read"),
        (prefix("shared/"), "read"),
    ):
        given = owner.call(
            "access_grant",
            {
                "action": "grant",
                "holder": {"kind": "principal", "name": "wren"},
                "scope": scope,
                "verb": verb,
            },
        )
        assert given["outcome"] == "applied", given

    mine = writer.call("text_write", {"path": "notes/a.md", "body": "first"})["receipt"]
    moved = refused(writer, "item_move", {"from": "notes/a.md", "to": "plans/a.md"})
    assert moved["code"] == "no_grant", moved

    edit = {"based_on": 1, "edits": [{"before": 0, "new_text": "x"}]}
    not_there = writer.call("text_edit", {"item_id": hidden["item_id"], **edit})
    assert not_there["outcome"] == "rejected", not_there
    assert not_there["violations"][0]["code"] == "not_found", not_there
    read_only = refused(writer, "text_edit", {"item_id": shown["item_id"], **edit})
    assert read_only["code"] == "no_grant", read_only
    gone = writer.call("item_delete", {"item_id": hidden["item_id"]})
    assert gone["outcome"] == "rejected" and gone["violations"][0]["code"] == "not_found", gone

    taken = owner.call(
        "access_grant",
        {
            "action": "revoke",
            "holder": {"kind": "principal", "name": "wren"},
            "scope": prefix("notes/"),
            "verb": "write",
        },
    )
    assert taken["outcome"] == "applied", taken
    late = refused(writer, "text_write", {"path": "notes/b.md", "body": "after the revocation"})
    assert late["code"] == "no_grant", late
    assert writer.call("text_read", {"path": "notes/a.md"})["outcome"] == "served"
    assert mine["position"] < taken["position"]


def content(address: str, token: str, digest: str, body: bytes | None = None) -> tuple[int, dict]:
    host, port = address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    method = "GET" if body is None else "PUT"
    connection.request(
        method, f"/content/{digest}", body=body, headers={"Authorization": f"Bearer {token}"}
    )
    response = connection.getresponse()
    raw = response.read()
    connection.close()
    payload = json.loads(raw) if raw.startswith(b"{") else {}
    return response.status, payload


def test_media_bytes_are_fetched_and_uploaded_within_the_grants(home_daemon):
    """C8: a reader of one prefix fetches the bytes of a media item there and
    is told bytes elsewhere are not stored; uploading needs a grant to write
    some media item."""
    owner_token = home_daemon.run("token").stdout.strip()
    owner = Mcp(home_daemon.address, owner_token)
    stored = {}
    for path, data in (
        ("projects/alpha/a.bin", b"alpha bytes"),
        ("projects/beta/b.bin", b"beta bytes"),
    ):
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        assert content(home_daemon.address, owner_token, digest, data)[0] in (200, 201)
        written = owner.call(
            "media_write",
            {
                "path": path,
                "media_type": "application/octet-stream",
                "size": len(data),
                "digest": digest,
            },
        )
        assert written["outcome"] == "applied", written
        stored[path] = digest

    reader = issue(
        home_daemon,
        "reader",
        "--principal",
        "reader",
        "--kind",
        "human",
        "--grant",
        "read@default:projects/alpha/",
    )
    secret = reader.token
    assert secret is not None
    assert content(home_daemon.address, secret, stored["projects/alpha/a.bin"])[0] == 200
    status, refused_bytes = content(home_daemon.address, secret, stored["projects/beta/b.bin"])
    missing = "sha256:" + "0" * 64
    assert (status, refused_bytes["error"]["code"]) == (404, "content_missing")
    assert content(home_daemon.address, secret, missing)[0] == 404
    upload = b"reader's bytes"
    status, said = content(
        home_daemon.address, secret, "sha256:" + hashlib.sha256(upload).hexdigest(), upload
    )
    assert (status, said["error"]["code"]) == (401, "no_grant"), said

    writer = issue(
        home_daemon,
        "writer",
        "--principal",
        "writer",
        "--kind",
        "human",
        "--grant",
        "write@default:projects/alpha/",
    )
    writer_token = writer.token
    assert writer_token is not None
    status, _ = content(
        home_daemon.address, writer_token, "sha256:" + hashlib.sha256(upload).hexdigest(), upload
    )
    assert status in (200, 201)
