"""End-to-end tests for the search line.

Literal search needs no declaration and no index: it scans the current state
and returns passages with their byte ranges. Keyword search has no provider
in this slice and must say so by name rather than degrade into literal.
"""

from __future__ import annotations

import pytest
from support import Daemon, Mcp, build_binary, TOKENS


@pytest.fixture()
def daemon(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


def test_literal_search_finds_written_text(client):
    client.call("text_write", {"path": "notes/a.md", "body": "alpha one\n\nbeta alpha two"})
    client.call("text_write", {"path": "notes/b.md", "body": "gamma"})
    result = client.call("search", {"query": "alpha", "mode": "literal"})
    assert result["outcome"] == "served"
    assert result["mode"] == "literal"
    assert result["total"] == 2
    assert not result["partial"]
    assert [hit["path"] for hit in result["hits"]] == ["notes/a.md", "notes/a.md"]
    assert result["coverage"] == {"head": result["position"], "readiness": "ready"}


def test_literal_is_case_sensitive_and_returns_empty_served(client):
    client.call("text_write", {"path": "a.md", "body": "Hello"})
    upper = client.call("search", {"query": "Hello", "mode": "literal"})
    lower = client.call("search", {"query": "hello", "mode": "literal"})
    assert upper["total"] == 1
    assert lower == {
        "outcome": "served",
        "mode": "literal",
        "hits": [],
        "total": 0,
        "partial": False,
        "position": lower["position"],
        "coverage": {"head": lower["position"], "readiness": "ready"},
    }


def test_a_hit_range_reads_back_exactly(client):
    body = "first paragraph\n\nsecond paragraph with needle\n"
    client.call("text_write", {"path": "a.md", "body": body})
    hit = client.call("search", {"query": "needle", "mode": "literal"})["hits"][0]
    read = client.call(
        "text_read",
        {"path": "a.md", "start": hit["range"]["start"], "end": hit["range"]["end"]},
    )
    assert read["outcome"] == "served"
    assert read["range"] == hit["range"]
    assert read["size"] == len(body.encode())
    assert "needle" in read["item"]["body"]
    assert read["item"]["version"] == hit["version"]


def test_a_page_is_bounded_and_the_cursor_continues(client):
    for index in range(4):
        client.call("text_write", {"path": f"p{index}.md", "body": "needle"})
    first = client.call("search", {"query": "needle", "mode": "literal", "limit": 2})
    assert len(first["hits"]) == 2
    assert first["total"] == 4
    assert first["partial"]
    second = client.call(
        "search", {"query": "needle", "mode": "literal", "limit": 2, "cursor": first["next"]}
    )
    assert [hit["path"] for hit in second["hits"]] == ["p2.md", "p3.md"]
    assert second["total"] == 4
    assert not second["partial"]
    assert "next" not in second


def test_bounds_and_admission_are_named(client):
    is_error, payload = client.call_raw("search", {"query": "", "mode": "literal"})
    assert is_error and payload["code"] == "invalid_request"
    is_error, payload = client.call_raw(
        "search", {"query": "a", "mode": "literal", "limit": 51}
    )
    assert is_error and payload["code"] == "limit_too_large"
    is_error, payload = client.call_raw(
        "search", {"query": "a" * 1025, "mode": "literal"}
    )
    assert is_error and payload["code"] == "query_too_large"

    client.call("text_write", {"path": "a.md", "body": "abc"})
    for start, end in [(2, 1), (0, 3)]:
        is_error, payload = client.call_raw(
            "text_read", {"path": "a.md", "start": start, "end": end}
        )
        assert is_error and payload["code"] == "range_invalid"


def test_keyword_without_a_provider_is_unsupported(client):
    is_error, payload = client.call_raw("search", {"query": "anything"})
    assert is_error
    assert payload["code"] == "unsupported"


def test_search_can_demand_a_position(client):
    written = client.call("text_write", {"path": "a.md", "body": "alpha"})
    ahead = written["receipt"]["position"] + 1
    result = client.call(
        "search", {"query": "alpha", "mode": "literal", "at_least": ahead}
    )
    assert result["outcome"] == "not_caught_up"
    assert result["requested"] == ahead


def test_two_tenants_do_not_see_each_other(daemon):
    first = Mcp(daemon.address, token="token-a")
    second = Mcp(daemon.address, token="token-b")
    first.call("text_write", {"path": "a.md", "body": "tenant a secret"})
    second.call("text_write", {"path": "a.md", "body": "tenant b secret"})
    assert first.call("search", {"query": "tenant a", "mode": "literal"})["total"] == 1
    assert second.call("search", {"query": "tenant a", "mode": "literal"})["total"] == 0


def test_search_requires_a_read_grant(daemon):
    reader = Mcp(daemon.address, token="token-a-read")
    assert reader.call("search", {"query": "x", "mode": "literal"})["total"] == 0
    assert TOKENS["token-a-read"]["verbs"] == ["read"]
