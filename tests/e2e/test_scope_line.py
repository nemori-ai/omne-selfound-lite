"""The ninth run's read scope on a real daemon: a reader shared one prefix
and two types sees exactly that part, counted and paged as its own.

C8: listing, literal and keyword search, lineage both ways, the walk, the
change feed and history give the reader only what it may read; totals count
only that; paging neither repeats nor skips; an item by identifier it may
not read answers as one that does not exist; a grant's node is found by no
general read; grant changes go only to a reader that may share.
C10: describe says the caller's kind and where it reads, and lists the
grants access path.
"""

from __future__ import annotations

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


def written(client: Mcp, path: str, body: str, sources: list[dict] | None = None) -> dict:
    arguments: dict = {"path": path, "body": body}
    if sources:
        arguments["derived_from"] = {"kind": "summary", "processor": "e2e", "sources": sources}
    receipt = client.call("text_write", arguments)
    assert receipt["outcome"] == "applied", receipt
    return receipt["receipt"]


def give(owner: Mcp, scope: dict, verb: str = "read") -> dict:
    given = owner.call(
        "access_grant",
        {
            "action": "grant",
            "holder": {"kind": "principal", "name": "bob"},
            "scope": scope,
            "verb": verb,
        },
    )
    assert given["outcome"] == "applied", given
    return given


def every_page(client: Mcp, tool: str, arguments: dict, items: str, key) -> tuple[list, set]:
    seen, totals, cursor = [], set(), None
    while True:
        page = client.call(tool, {**arguments, **({"cursor": cursor} if cursor else {})})
        totals.add(page["total"])
        seen.extend(key(item) for item in page[items])
        cursor = page.get("next")
        if not cursor:
            return seen, totals


ALPHA = ["projects/alpha/a.md", "projects/alpha/b.md", "projects/alpha/e.md"]


def test_a_reader_shared_one_prefix_sees_only_that_prefix(home_daemon):
    """C8, C10: what a reader shared one prefix and two types is shown and
    counted, by every general read, and what it is told about itself."""
    owner = Mcp(home_daemon.address, home_daemon.run("token").stdout.strip())
    bob = issue(home_daemon, "bob", "--principal", "bob", "--kind", "human")

    a = written(owner, "projects/alpha/a.md", "tide alpha")
    written(owner, "projects/alpha/b.md", "tide bravo")
    c = written(owner, "projects/beta/c.md", "tide charlie")
    d = written(owner, "notes/d.md", "tide delta", [{"item_id": a["item_id"], "version": 1}])
    written(
        owner,
        "projects/alpha/e.md",
        "tide echo",
        [{"item_id": c["item_id"], "version": 1}, {"item_id": d["item_id"], "version": 1}],
    )
    for name, kind in (("task", "node"), ("secret", "node")):
        defined = owner.call("type_define", {"name": name, "kind": kind, "fields": []})
        assert defined["outcome"] in ("applied", "unchanged"), defined
    about = owner.call(
        "type_define",
        {"name": "about", "kind": "edge", "fields": [], "from": ["task"], "to": ["task"]},
    )
    assert about["outcome"] == "applied", about
    graph = owner.call(
        "graph_write",
        {
            "nodes": [
                {"type": "task", "key": "t1", "fields": []},
                {"type": "task", "key": "t2", "fields": []},
                {"type": "secret", "key": "s1", "fields": []},
            ],
            "edges": [
                {
                    "type": "about",
                    "from": {"type": "task", "key": "t1"},
                    "to": {"type": "task", "key": "t2"},
                }
            ],
        },
    )
    assert graph["outcome"] == "applied", graph

    grant = give(owner, {"kind": "prefix", "domain": "default", "prefix": "projects/alpha/"})
    for name in ("task", "about"):
        give(owner, {"kind": "type", "domain": "default", "type": name})
    is_error, unknown = owner.call_raw(
        "access_grant",
        {
            "action": "grant",
            "holder": {"kind": "principal", "name": "bob"},
            "scope": {"kind": "type", "domain": "default", "type": "nothing"},
            "verb": "read",
        },
    )
    assert is_error and unknown["code"] == "type_not_found", unknown

    # Listing: every page, each total only what bob reads.
    for prefix in ("", "projects/"):
        paths, totals = every_page(
            bob, "item_list", {"prefix": prefix, "limit": 1}, "items", lambda i: i["path"]
        )
        assert (paths, totals) == (ALPHA, {3}), (prefix, paths, totals)
    owner_paths, _ = every_page(owner, "item_list", {"limit": 2}, "items", lambda i: i["path"])
    assert len(owner_paths) == 5

    # Search, both modes.
    for mode in ("literal", "keyword"):
        hits, totals = every_page(
            bob, "search", {"query": "tide", "mode": mode, "limit": 1}, "hits", lambda h: h["path"]
        )
        assert (sorted(hits), totals) == (ALPHA, {3}), (mode, hits, totals)

    # Lineage: sources and derived items bob cannot read are not shown.
    e_sources = bob.call("item_lineage", {"path": "projects/alpha/e.md", "direction": "sources"})
    assert (e_sources["sources"], e_sources["total"]) == ([], 0), e_sources
    assert (
        owner.call("item_lineage", {"path": "projects/alpha/e.md", "direction": "sources"})["total"]
        == 2
    )
    a_derived = bob.call("item_lineage", {"path": "projects/alpha/a.md", "direction": "derived"})
    assert (a_derived["derived"], a_derived["total"]) == ([], 0), a_derived

    # One item: by path refused, by identifier not there.
    is_error, refused = bob.call_raw("text_read", {"path": "projects/beta/c.md"})
    assert is_error and refused["code"] == "no_grant", refused
    hidden = bob.call("text_read", {"item_id": c["item_id"]})
    missing = bob.call("text_read", {"item_id": "00000000-0000-0000-0000-000000000000"})
    assert hidden["outcome"] == missing["outcome"] == "not_found", (hidden, missing)
    assert set(hidden) == set(missing)

    # Nodes and edges by type.
    nodes, totals = every_page(
        bob, "node_list", {"type": "task", "limit": 1}, "nodes", lambda n: n["key"]
    )
    assert (nodes, totals) == (["t1", "t2"], {2})
    is_error, refused = bob.call_raw("node_list", {"type": "secret"})
    assert is_error and refused["code"] == "no_grant", refused
    walked = bob.call("graph_walk", {"from": {"type": "task", "key": "t1"}})
    assert [edge["type"] for edge in walked["edges"]] == ["about"], walked

    # A grant's node is found by no general read.
    for tool, arguments in (
        ("item_history", {"item_id": grant["item_id"]}),
        ("node_read", {"node": {"id": grant["item_id"]}}),
    ):
        answer = owner.call(tool, arguments)
        assert answer["outcome"] == "not_found", (tool, answer)

    # The feed: bob's texts are alpha's, and no grant changes for him.
    feed = bob.call("changes", {"limit": 100})
    texts = {change["path"] for change in feed["changes"] if change["kind"] == "text"}
    assert texts == set(ALPHA), feed
    assert not [change for change in feed["changes"] if change["kind"] in ("grant", "boundary")]
    assert feed["next"] == feed["head"]
    owned = owner.call("changes", {"limit": 100})
    assert [change["kind"] for change in owned["changes"]].count("grant") == 3, owned

    # What bob is told about himself.
    told = bob.call("describe", {})
    caller = told["caller"]
    assert (caller["kind"], caller["reads"]) == (
        "human",
        [{"domain": "default", "prefixes": ["projects/alpha/"], "types": ["about", "task"]}],
    ), caller
    assert "grants" in [path["name"] for path in told["access_paths"]]
