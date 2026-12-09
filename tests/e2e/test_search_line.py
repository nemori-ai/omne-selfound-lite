"""End-to-end tests for the search line.

Literal search needs no declaration and no index: it scans the current state
and returns passages with their byte ranges. Keyword search has no provider
in this slice and must say so by name rather than degrade into literal.
"""

from __future__ import annotations

import pytest
from support import TOKENS, Daemon, Mcp, build_binary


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
    is_error, payload = client.call_raw("search", {"query": "a", "mode": "literal", "limit": 51})
    assert is_error and payload["code"] == "limit_too_large"
    is_error, payload = client.call_raw("search", {"query": "a" * 1025, "mode": "literal"})
    assert is_error and payload["code"] == "query_too_large"

    client.call("text_write", {"path": "a.md", "body": "abc"})
    for start, end in [(2, 1), (0, 3)]:
        is_error, payload = client.call_raw(
            "text_read", {"path": "a.md", "start": start, "end": end}
        )
        assert is_error and payload["code"] == "range_invalid"


def test_keyword_without_a_provider_is_unsupported(tmp_path):
    build_binary()
    server = Daemon(tmp_path, {"ENGRAM_KEYWORD_INDEX": "off"})
    try:
        client = Mcp(server.address)
        is_error, payload = client.call_raw("search", {"query": "anything"})
        assert is_error
        assert payload["code"] == "unsupported"
        client.call("text_write", {"path": "a.md", "body": "alpha"})
        assert client.call("search", {"query": "alpha", "mode": "literal"})["total"] == 1
    finally:
        server.stop()


DOCS = {
    "en.md": "The quick brown fox jumps over the lazy dog. Café naïve API memory.",
    "zh.md": "我们用 Rust 写了一个记忆系统。",
    "tw.md": "這個記憶系統支援繁體檢索。",
    "ja.md": "東京都で検索エンジンを開発しています。",
    "ko.md": "서울에서 검색 엔진을 만들고 있어요.",
    "mix.md": "我们 use Rust to build an engram 记忆 search engine.",
    "trap.md": "记录与回忆是两件事。",
}


def seed(client):
    for path, body in DOCS.items():
        client.call("text_write", {"path": path, "body": body})


def test_keyword_multilingual_matrix(client):
    seed(client)
    cases = [
        ("fox", "en.md"),
        ("记忆", "zh.md"),
        ("記憶", "tw.md"),
        ("検索", "ja.md"),
        ("검색", "ko.md"),
        ("记忆", "mix.md"),
    ]
    for term, expected in cases:
        result = client.call("search", {"query": term})
        assert result["mode"] == "keyword", term
        assert expected in [hit["path"] for hit in result["hits"]], term


def test_width_case_and_diacritics_match(client):
    seed(client)
    assert "en.md" in [hit["path"] for hit in client.call("search", {"query": "API"})["hits"]]
    assert "en.md" in [hit["path"] for hit in client.call("search", {"query": "cafe"})["hits"]]
    assert "en.md" in [hit["path"] for hit in client.call("search", {"query": "CAFÉ"})["hits"]]


def test_simplified_and_traditional_cross_and_the_trap_stays_out(client):
    seed(client)
    assert "tw.md" in [hit["path"] for hit in client.call("search", {"query": "记忆"})["hits"]]
    assert "zh.md" in [hit["path"] for hit in client.call("search", {"query": "記憶"})["hits"]]
    trap = client.call("search", {"query": "记忆"})
    assert "trap.md" not in [hit["path"] for hit in trap["hits"]]


def test_overwrite_drops_old_terms(client):
    client.call("text_write", {"path": "a.md", "body": "old alpha"})
    assert client.call("search", {"query": "alpha"})["total"] == 1
    client.call("text_write", {"path": "a.md", "body": "new beta"})
    assert client.call("search", {"query": "alpha"})["total"] == 0
    beta = client.call("search", {"query": "beta"})
    assert beta["total"] == 1
    assert beta["hits"][0]["version"] == 2


def test_keyword_reads_own_write_and_can_be_quoted(client):
    written = client.call("text_write", {"path": "a.md", "body": "alpha needle"})
    position = written["receipt"]["position"]
    result = client.call("search", {"query": "needle", "at_least": position})
    assert result["outcome"] == "served"
    assert result["position"] >= position
    assert result["coverage"]["readiness"] == "ready"
    hit = result["hits"][0]
    read = client.call(
        "text_read",
        {"path": hit["path"], "start": hit["range"]["start"], "end": hit["range"]["end"]},
    )
    assert read["outcome"] == "served"
    assert "needle" in read["item"]["body"]


def test_keyword_pages_do_not_repeat(client):
    for index in range(5):
        client.call("text_write", {"path": f"p{index}.md", "body": "shared needle"})
    seen = []
    cursor = None
    for _ in range(5):
        arguments = {"query": "needle", "limit": 2}
        if cursor:
            arguments["cursor"] = cursor
        page = client.call("search", arguments)
        seen.extend(hit["path"] for hit in page["hits"])
        if not page["partial"]:
            break
        cursor = page["next"]
    assert sorted(seen) == [f"p{index}.md" for index in range(5)]


def test_keyword_and_literal_admission(client):
    for arguments in [
        {"query": ""},
        {"query": "   "},
        {"query": "a", "limit": 51},
        {"query": "a" * 1025},
        {"query": "a", "mode": "literal", "match": "any"},
    ]:
        is_error, payload = client.call_raw("search", arguments)
        assert is_error, arguments
        assert payload["code"] in {"invalid_request", "limit_too_large", "query_too_large"}


def test_search_can_demand_a_position(client):
    written = client.call("text_write", {"path": "a.md", "body": "alpha"})
    ahead = written["receipt"]["position"] + 1
    result = client.call("search", {"query": "alpha", "mode": "literal", "at_least": ahead})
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


def test_a_failed_projection_is_visible_and_recovers(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "a.md", "body": "first needle"})
        keywords = tmp_path / "tenant-a" / "index" / "keyword"
        assert keywords.is_dir(), "the index directory exists after one write"
        keywords.chmod(0o500)
        try:
            written = client.call("text_write", {"path": "b.md", "body": "second needle"})
            codes = [warning["code"] for warning in written["receipt"]["warnings"]]
            assert "index_behind" in codes, written
            page = client.call("search", {"query": "needle"})
            assert page["outcome"] == "served"
            assert page["coverage"]["readiness"] == "stale"
            assert page["position"] < page["coverage"]["head"]
            behind = client.call(
                "search",
                {"query": "needle", "at_least": written["receipt"]["position"]},
            )
            assert behind["outcome"] == "not_caught_up"
            # The index still holds the first version of a.md. Once the item
            # has moved on, that candidate is not served: the index proposes,
            # the current state decides.
            assert [hit["path"] for hit in page["hits"]] == ["a.md"]
            client.call("text_write", {"path": "a.md", "body": "fresh needle"})
            moved_on = client.call("search", {"query": "needle"})
            assert moved_on["outcome"] == "served"
            assert moved_on["hits"] == []
            client.call("text_write", {"path": "c.md", "body": "third needle"})
            client.call("text_write", {"path": "d.md", "body": "fourth needle"})
            is_error, payload = client.call_raw("search", {"query": "needle"})
            assert is_error
            assert payload["code"] == "degraded"
            assert client.call("search", {"query": "needle", "mode": "literal"})["total"] >= 1
        finally:
            keywords.chmod(0o755)
        recovered = client.call("text_write", {"path": "e.md", "body": "fifth needle"})
        assert "index_behind" not in [w["code"] for w in recovered["receipt"]["warnings"]]
        page = client.call("search", {"query": "needle"})
        assert page["coverage"]["readiness"] == "ready"
    finally:
        server.stop()


def _search_page(client):
    return client.call("search", {"query": "needle", "limit": 50})


@pytest.mark.data_files
def test_deleting_the_index_and_restarting_reproduces_the_hits(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    client = Mcp(server.address)
    client.call("text_write", {"path": "a.md", "body": "first needle"})
    client.call("text_write", {"path": "b.md", "body": "second needle"})
    before = _search_page(client)
    log = tmp_path / "tenant-a" / "log.jsonl"
    log_digest = log.read_bytes()
    server.stop()

    import shutil

    shutil.rmtree(tmp_path / "tenant-a" / "index" / "keyword")
    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        after = _search_page(client)
        assert after["total"] == before["total"] == 2
        assert [hit["path"] for hit in after["hits"]] == [hit["path"] for hit in before["hits"]]
        assert after["position"] == before["position"] == after["coverage"]["head"]
        assert log.read_bytes() == log_digest, "the log is not rewritten"
    finally:
        server.stop()


@pytest.mark.data_files
def test_rebuild_index_reports_each_tenant(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    client = Mcp(server.address)
    client.call("text_write", {"path": "a.md", "body": "alpha"})
    server.stop()

    import json
    import os
    import subprocess

    from support import BINARY, TOKENS

    env = os.environ.copy()
    env.update(
        {
            "ENGRAM_DATA_ROOT": str(tmp_path),
            "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        }
    )
    result = subprocess.run(
        [str(BINARY), "rebuild-index"], capture_output=True, text=True, env=env, check=False
    )
    assert result.returncode == 0, result.stderr
    assert "indexed through 1 of 1" in result.stdout

    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        page = client.call("search", {"query": "alpha"})
        assert page["total"] == 1
        assert page["coverage"]["readiness"] == "ready"
    finally:
        server.stop()


def test_a_disabled_index_catches_up_on_restart(tmp_path):
    build_binary()
    server = Daemon(tmp_path, {"ENGRAM_KEYWORD_INDEX": "off"})
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "a.md", "body": "alpha beta"})
        client.call("text_write", {"path": "b.md", "body": "gamma beta"})
        is_error, payload = client.call_raw("search", {"query": "beta"})
        assert is_error and payload["code"] == "unsupported"
    finally:
        server.stop()

    server = Daemon(tmp_path)
    try:
        client = Mcp(server.address)
        page = client.call("search", {"query": "beta"})
        assert page["total"] == 2
        assert page["position"] == page["coverage"]["head"]
    finally:
        server.stop()


def test_a_path_prefix_narrows_the_index(client):
    client.call("text_write", {"path": "notes/a.md", "body": "prefix needle"})
    client.call("text_write", {"path": "archive/b.md", "body": "prefix needle"})
    result = client.call("search", {"query": "needle", "prefix": "notes/"})
    assert [hit["path"] for hit in result["hits"]] == ["notes/a.md"]
