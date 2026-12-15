"""The tenth run's domains on a real daemon: a tenant keeps several domains,
each with its own paths, types, feed and keyword hits.

C13: domain_create makes `research` once and answers it as standing after;
the same path in two domains is two items; a type declared in one does not
exist in the other; a request without `domain` lands in the default domain;
a domain that does not exist, or that the caller reads nothing in, answers
domain_not_found; a grant on a domain reaches that domain only; every change
in the feed names its domain; a keyword search hits only the domain asked;
the file backend materialises each domain in its own directory; all of it
holds after a restart.
"""

from __future__ import annotations

import os
import pathlib
import subprocess

import pytest
from support import BINARY, COMPOSITION, Mcp, build_binary, composition_env
from test_identity_line import HANDSHAKE, HomeDaemon, eventually, post


@pytest.fixture()
def home(tmp_path):
    return tmp_path / "home"


class DomainDaemon(HomeDaemon):
    """A daemon started from a home directory on the composition under test."""

    def __init__(self, home: pathlib.Path):
        build_binary()
        home.mkdir(parents=True, exist_ok=True)
        self.env = {
            "PATH": os.environ["PATH"],
            "ENGRAM_HOME": str(home),
            "ENGRAM_BIND": "127.0.0.1:0",
            **composition_env(home / "data", COMPOSITION),
        }
        self.process = subprocess.Popen(
            [str(BINARY)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=self.env
        )
        stdout = self.process.stdout
        assert stdout is not None
        line = stdout.readline().strip()
        assert line.startswith("LISTENING "), line
        self.address = line.split(" ", 1)[1]


def started(home: pathlib.Path) -> HomeDaemon:
    return DomainDaemon(home)


def owner_of(daemon: HomeDaemon) -> Mcp:
    return Mcp(daemon.address, daemon.run("token").stdout.strip())


def issue(daemon: HomeDaemon, name: str, *flags: str) -> Mcp:
    issued = daemon.run("identity", "issue", "--name", name, "--tenant", "default", *flags)
    assert issued.returncode == 0, issued.stderr
    secret = issued.stdout.strip()
    assert eventually(lambda: post(daemon.address, "/mcp", HANDSHAKE, secret)[0] == 200)
    return Mcp(daemon.address, secret)


def refused(client: Mcp, tool: str, arguments: dict) -> dict:
    is_error, payload = client.call_raw(tool, arguments)
    assert is_error, f"{tool} was not refused: {payload}"
    return payload


def applied(client: Mcp, tool: str, arguments: dict) -> dict:
    answer = client.call(tool, arguments)
    assert answer["outcome"] == "applied", answer
    return answer


def test_two_domains_keep_their_own_paths_types_and_feed(home):
    """C13: one path, two items; types and searches stay in their domain."""
    daemon = started(home)
    try:
        owner = owner_of(daemon)
        created = applied(owner, "domain_create", {"name": "research"})
        again = owner.call("domain_create", {"name": "research"})
        assert (again["outcome"], again["position"]) == ("unchanged", created["position"])
        assert owner.call("domain_create", {"name": "default"})["outcome"] == "unchanged"
        for bad in ("_system", "Research", "re search", ""):
            assert refused(owner, "domain_create", {"name": bad})["code"] == "invalid_request"

        here = applied(owner, "text_write", {"path": "notes/a.md", "body": "tide in default"})
        there = applied(
            owner,
            "text_write",
            {"path": "notes/a.md", "body": "tide in research", "domain": "research"},
        )
        assert here["receipt"]["item_id"] != there["receipt"]["item_id"]
        assert owner.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "tide in default"
        explicit = owner.call("text_read", {"path": "notes/a.md", "domain": "default"})
        assert explicit["item"]["body"] == "tide in default"
        research = owner.call("text_read", {"path": "notes/a.md", "domain": "research"})
        assert research["item"]["body"] == "tide in research"
        listed = owner.call("item_list", {"prefix": "", "domain": "research"})
        assert [item["path"] for item in listed["items"]] == ["notes/a.md"], listed

        defined = owner.call(
            "type_define", {"kind": "node", "name": "task", "fields": [], "domain": "research"}
        )
        assert defined["outcome"] == "applied", defined
        names = [entry["name"] for entry in owner.call("type_list", {})["types"]]
        assert "task" not in names
        names = [
            entry["name"] for entry in owner.call("type_list", {"domain": "research"})["types"]
        ]
        assert "task" in names

        for mode in ("literal", "keyword"):
            asked = {"query": "tide", "mode": mode, "domain": "research"}
            found = owner.call("search", {**asked, "at_least": there["receipt"]["position"]})
            assert [hit["item_id"] for hit in found["hits"]] == [there["receipt"]["item_id"]], (
                mode,
                found,
            )
            assert found["total"] == 1

        # Each domain's feed holds its own changes, each naming its domain.
        for domain in ("default", "research"):
            feed = owner.call("changes", {"limit": 100, "domain": domain})
            texts = {
                (change["path"], change["domain"])
                for change in feed["changes"]
                if change["kind"] == "text"
            }
            assert texts == {("notes/a.md", domain)}, feed

        for tool, arguments in (
            ("text_read", {"path": "notes/a.md", "domain": "nowhere"}),
            ("text_write", {"path": "notes/a.md", "body": "x", "domain": "nowhere"}),
            ("item_list", {"prefix": "", "domain": "nowhere"}),
        ):
            assert refused(owner, tool, arguments)["code"] == "domain_not_found", tool
    finally:
        daemon.stop()

    # The same after a restart, and each domain is its own directory of files.
    daemon = started(home)
    try:
        owner = owner_of(daemon)
        research = owner.call("text_read", {"path": "notes/a.md", "domain": "research"})
        assert research["item"]["body"] == "tide in research"
        assert owner.call("text_read", {"path": "notes/a.md"})["item"]["body"] == "tide in default"
    finally:
        daemon.stop()
    if COMPOSITION == "file":
        tenant = home / "data" / "default"
        assert (tenant / "files" / "notes" / "a.md").read_text() == "tide in default"
        mirrored = tenant / "domains" / "research" / "files" / "notes" / "a.md"
        assert mirrored.read_text() == "tide in research"


def test_a_grant_on_a_domain_reaches_that_domain_only(home):
    """C13: a domain grant opens one domain; a domain the caller reads
    nothing in answers as one that does not exist."""
    daemon = started(home)
    try:
        owner = owner_of(daemon)
        created = {
            name: applied(owner, "domain_create", {"name": name})["position"]
            for name in ("research", "secret")
        }
        # A domain created after another is answered, standing, where it was
        # created, not where the log starts.
        again = owner.call("domain_create", {"name": "secret"})
        assert (again["outcome"], again["position"]) == ("unchanged", created["secret"])
        assert created["secret"] != created["research"]
        for domain in ("default", "research", "secret"):
            applied(owner, "text_write", {"path": "notes/a.md", "body": domain, "domain": domain})
        bob = issue(daemon, "bob", "--principal", "bob", "--kind", "human")
        applied(
            owner,
            "access_grant",
            {
                "action": "grant",
                "holder": {"kind": "principal", "name": "bob"},
                "scope": {"kind": "domain", "domain": "research"},
                "verb": "read",
            },
        )
        read = bob.call("text_read", {"path": "notes/a.md", "domain": "research"})
        assert read["item"]["body"] == "research"
        assert refused(bob, "text_read", {"path": "notes/a.md"})["code"] == "no_grant"
        # A grant on a domain the tenant does not have is refused as one that
        # does not exist, even for an owner who reads everywhere.
        nowhere = refused(
            owner,
            "access_grant",
            {
                "action": "grant",
                "holder": {"kind": "principal", "name": "bob"},
                "scope": {"kind": "domain", "domain": "nowhere"},
                "verb": "read",
            },
        )
        assert nowhere["code"] == "domain_not_found", nowhere
        hidden = refused(bob, "text_read", {"path": "notes/a.md", "domain": "secret"})
        missing = refused(bob, "text_read", {"path": "notes/a.md", "domain": "nowhere"})
        assert hidden["code"] == missing["code"] == "domain_not_found"
        assert hidden["message"].replace("secret", "nowhere") == missing["message"]
    finally:
        daemon.stop()
