"""End-to-end tests for the faces line: what a session is told, and what it can ask.

Every test drives the real daemon over HTTP. Each one names the acceptance
criterion it proves. What `describe` says is checked against what the same
daemon then does, never against its own wording.
"""

from __future__ import annotations

import json
import re

import pytest
from support import TOOLS, Daemon, Mcp, build_binary

ACCESS_PATHS = [
    "by_path",
    "by_version",
    "history",
    "by_prefix",
    "literal_search",
    "keyword_search",
    "semantic_search",
    "lineage",
    "media_range",
    "by_key",
    "by_type",
    "adjacency",
    "types",
    "changes",
    "range_location",
    "grants",
    "domains",
    "model",
]


def start(tmp_path, **env) -> Daemon:
    build_binary()
    return Daemon(tmp_path, extra_env={key: str(value) for key, value in env.items()})


@pytest.fixture()
def daemon(tmp_path):
    server = start(tmp_path)
    yield server
    server.stop()


def described(client: Mcp, **arguments) -> dict:
    result = client.call("describe", arguments)
    assert result["outcome"] == "served", result
    return result


def path_status(description: dict) -> dict[str, dict]:
    return {path["name"]: path for path in description["access_paths"]}


def names(text: str, name: str) -> bool:
    return re.search(rf"(?<![A-Za-z0-9_]){re.escape(name)}(?![A-Za-z0-9_])", text) is not None


# --- C20: the session instructions -------------------------------------------


def test_every_session_is_told_what_the_store_is_and_names_every_tool(daemon):
    """C20: instructions come with initialize, fit in 2 KiB and name each listed tool."""
    client = Mcp(daemon.address)
    instructions = client.server.get("instructions")
    assert isinstance(instructions, str) and instructions.strip()
    assert len(instructions.encode()) <= 2048
    listed = [tool["name"] for tool in client.tools()]
    assert listed == TOOLS
    assert [tool for tool in listed if not names(instructions, tool)] == []


def test_the_instructions_carry_nothing_that_was_stored(daemon):
    """C20: byte-identical before and after writes, and for two tenants."""
    before = Mcp(daemon.address).server["instructions"]
    writer = Mcp(daemon.address)
    for n in range(3):
        writer.call("text_write", {"path": f"notes/{n}.md", "body": f"secret fact {n}"})
    after = Mcp(daemon.address).server["instructions"]
    other_tenant = Mcp(daemon.address, token="token-b").server["instructions"]
    assert before == after == other_tenant
    assert "secret fact" not in after and "notes/" not in after


# --- C21: describe -------------------------------------------------------------


def test_describe_names_the_caller_and_lists_the_face_it_is_served_on(daemon):
    """C21: caller, tools equal to tools/list, nine access paths."""
    client = Mcp(daemon.address)
    description = described(client)
    # Later runs add members to the caller; these three stay as they were.
    assert {key: description["caller"][key] for key in ("tenant", "subject", "verbs")} == {
        "tenant": "tenant-a",
        "subject": "agent-a",
        "verbs": ["read", "write"],
    }
    assert [tool["name"] for tool in description["tools"]] == [
        tool["name"] for tool in client.tools()
    ]
    assert all(tool["summary"] for tool in description["tools"])
    assert "bare name" in description["tools_note"]
    assert [path["name"] for path in description["access_paths"]] == ACCESS_PATHS
    assert path_status(description)["semantic_search"]["status"] == "unsupported"
    assert description["service"]["contract"] == "engram/v1"


def test_the_limit_describe_reports_is_the_one_enforced(tmp_path):
    """C21: sources_per_item set to 4 is reported as 4, and five citations are refused."""
    server = start(tmp_path, ENGRAM_SOURCES_PER_ITEM=4)
    try:
        client = Mcp(server.address)
        assert described(client)["limits"]["sources_per_item"] == 4
        receipts = [
            client.call("text_write", {"path": f"src/{n}.md", "body": "x"})["receipt"]
            for n in range(5)
        ]
        cites = [{"item_id": r["item_id"], "version": r["version"]} for r in receipts]
        claim = {"kind": "summary", "processor": "agent-a", "sources": cites}
        over = client.call("text_write", {"path": "out.md", "body": "y", "derived_from": claim})
        assert over["outcome"] == "rejected"
        assert over["violations"][0]["code"] == "too_many_sources"
        claim["sources"] = cites[:4]
        within = client.call("text_write", {"path": "out.md", "body": "y", "derived_from": claim})
        assert within["outcome"] == "applied"
    finally:
        server.stop()


def test_keyword_off_is_unsupported_in_describe_and_in_search(tmp_path):
    """C21: describe says unsupported and a keyword search is refused unsupported."""
    server = start(tmp_path, ENGRAM_KEYWORD_INDEX="off")
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "notes/a.md", "body": "alpha"})
        keyword = path_status(described(client))["keyword_search"]
        assert keyword["status"] == "unsupported"
        is_error, payload = client.call_raw("search", {"query": "alpha"})
        assert is_error and payload["code"] == "unsupported"
        literal = client.call("search", {"query": "alpha", "mode": "literal"})
        assert literal["outcome"] == "served" and literal["total"] == 1
    finally:
        server.stop()


def test_keyword_on_and_caught_up_is_ready_in_describe_and_in_search(daemon):
    """C21: describe says ready and a keyword search is served, also ready."""
    client = Mcp(daemon.address)
    receipt = client.call("text_write", {"path": "notes/a.md", "body": "alpha"})["receipt"]
    description = described(client, at_least=receipt["position"])
    assert path_status(description)["keyword_search"]["status"] == "ready"
    found = client.call("search", {"query": "alpha"})
    assert found["outcome"] == "served" and found["total"] == 1
    assert found["coverage"]["readiness"] == "ready"


def test_a_read_only_token_may_describe(daemon):
    """C21: describe needs only the read verb."""
    reader = Mcp(daemon.address, token="token-a-read")
    assert described(reader)["caller"]["verbs"] == ["read"]


def test_two_tenants_are_described_apart(daemon):
    """C21 and F-7: neither description carries the other's tenant or position."""
    a = Mcp(daemon.address, token="token-a")
    b = Mcp(daemon.address, token="token-b")
    for n in range(3):
        a.call("text_write", {"path": f"notes/{n}.md", "body": "x"})
    of_a, of_b = described(a), described(b)
    assert (of_a["position"], of_b["position"]) == (3, 0)
    assert "tenant-a" not in json.dumps(of_b) and "tenant-b" not in json.dumps(of_a)
    assert of_b["caller"]["tenant"] == "tenant-b"


def test_describe_waits_for_a_position_it_has_not_reached(daemon):
    """C21: at_least past the head is not_caught_up, as every read is."""
    result = Mcp(daemon.address).call("describe", {"at_least": 9})
    assert result == {"outcome": "not_caught_up", "watermark": 0, "requested": 9}


# --- C22: the tool face --------------------------------------------------------


def test_appending_at_an_empty_path_points_at_text_write(daemon):
    """C22: not_found, and the message names text_write."""
    result = Mcp(daemon.address).call("text_append", {"path": "notes/new.md", "addition": "x"})
    assert result["outcome"] == "rejected"
    violation = result["violations"][0]
    assert violation["code"] == "not_found"
    assert "text_write" in violation["message"]
