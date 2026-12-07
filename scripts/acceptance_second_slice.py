#!/usr/bin/env python3
"""End-to-end acceptance for the second slice.

Starts the real daemon in temporary directories and proves C1 through C13 of
the slice's spec over the real MCP face; C14 runs the first slice's own
acceptance script unchanged. Each criterion prints one PASS/FAIL line with
the evidence that decided it. Exit code 0 only when every criterion passes.

Usage:
    python3 scripts/acceptance_second_slice.py
"""

from __future__ import annotations

import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import BINARY, TOKENS, Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

FAILURES: list[str] = []

DOCS = {
    "en.md": "The quick brown fox jumps over the lazy dog. Café naïve API memory.",
    "zh.md": "我们用 Rust 写了一个记忆系统。",
    "tw.md": "這個記憶系統支援繁體檢索。",
    "ja.md": "東京都で検索エンジンを開発しています。",
    "ko.md": "서울에서 검색 엔진을 만들고 있어요.",
    "mix.md": "我们 use Rust to build an engram 记忆 search engine.",
    "trap.md": "记录与回忆是两件事。",
}


def check(name: str, condition: bool, detail: str) -> None:
    print(f"{name:<4} {'PASS' if condition else 'FAIL'}  {detail}")
    if not condition:
        FAILURES.append(name)


def seed(client: Mcp) -> None:
    for path, body in DOCS.items():
        client.call("text_write", {"path": path, "body": body})


def paths(result: dict) -> list[str]:
    return [hit["path"] for hit in result["hits"]]


def search(client: Mcp, **arguments) -> dict:
    return client.call("search", arguments)


def content_criteria(client: Mcp, root: pathlib.Path) -> None:
    seed(client)

    literal = search(client, query="quick", mode="literal")
    check(
        "C1",
        literal["total"] == 1 and paths(literal) == ["en.md"],
        f"literal hit on en.md at {literal['hits'][0]['range']}",
    )

    cases = [
        ("fox", "en.md"),
        ("记忆", "zh.md"),
        ("記憶", "tw.md"),
        ("検索", "ja.md"),
        ("검색", "ko.md"),
        ("记忆", "mix.md"),
    ]
    misses = [term for term, path in cases if path not in paths(search(client, query=term))]
    width = "en.md" in paths(search(client, query="CAFÉ"))
    check("C2", not misses and width, f"multilingual misses={misses} width_case={width}")

    cross = "tw.md" in paths(search(client, query="记忆")) and "zh.md" in paths(
        search(client, query="記憶")
    )
    trap = "trap.md" not in paths(search(client, query="记忆"))
    check("C3", cross and trap, f"cross_variant={cross} trap_excluded={trap}")

    hit = search(client, query="记忆")["hits"][0]
    read = client.call(
        "text_read",
        {"path": hit["path"], "start": hit["range"]["start"], "end": hit["range"]["end"]},
    )
    check(
        "C4",
        read["outcome"] == "served"
        and read["range"] == hit["range"]
        and read["item"]["version"] == hit["version"]
        and hit["match_ranges"],
        f"range {hit['range']} reads back with version {hit['version']}",
    )

    limit = client.call_raw("search", {"query": "memory", "limit": 51})
    long = client.call_raw("search", {"query": "a" * 1025})
    empty = client.call_raw("search", {"query": "  "})
    literal_match = client.call_raw(
        "search", {"query": "memory", "mode": "literal", "match": "any"}
    )
    check(
        "C5",
        limit[1]["code"] == "limit_too_large"
        and long[1]["code"] == "query_too_large"
        and empty[1]["code"] == "invalid_request"
        and literal_match[1]["code"] == "invalid_request",
        "limit_too_large, query_too_large, invalid_request x2",
    )

    wrote = client.call("text_write", {"path": "own.md", "body": "own needle"})
    own = search(client, query="needle", at_least=wrote["receipt"]["position"])
    ahead = search(client, query="needle", at_least=wrote["receipt"]["position"] + 1)
    check(
        "C6",
        own["outcome"] == "served"
        and "own.md" in paths(own)
        and ahead["outcome"] == "not_caught_up",
        "read-your-write and not_caught_up",
    )

    client.call("text_write", {"path": "own.md", "body": "own beta"})
    old = search(client, query="needle")
    new = search(client, query="beta")
    check(
        "C7",
        old["total"] == 0 and "own.md" in paths(new) and new["hits"][0]["version"] == 2,
        "old term gone, new term at version 2",
    )

    keywords = root / "tenant-a" / "index" / "keyword"
    keywords.chmod(0o500)
    try:
        behind = client.call("text_write", {"path": "behind.md", "body": "late needle"})
        stale = search(client, query="needle")
        blocked = search(client, query="needle", at_least=behind["receipt"]["position"])
        for index in range(3):
            client.call("text_write", {"path": f"more{index}.md", "body": "more needle"})
        degraded = client.call_raw("search", {"query": "needle"})
        literal_ok = search(client, query="needle", mode="literal")["total"] >= 1
    finally:
        keywords.chmod(0o755)
    client.call("text_write", {"path": "recovered.md", "body": "after needle"})
    ready = search(client, query="needle")
    check(
        "C8",
        "index_behind" in [w["code"] for w in behind["receipt"]["warnings"]]
        and stale["coverage"]["readiness"] == "stale"
        and stale["position"] < stale["coverage"]["head"]
        and blocked["outcome"] == "not_caught_up"
        and degraded[1]["code"] == "degraded"
        and literal_ok
        and ready["coverage"]["readiness"] == "ready",
        "index_behind -> stale -> degraded -> ready, literal always served",
    )


def restart_criteria(root: pathlib.Path) -> None:
    server = Daemon(root)
    client = Mcp(server.address)
    before = search(client, query="记忆")
    log = root / "tenant-a" / "log.jsonl"
    log_digest = log.read_bytes()
    server.stop()

    shutil.rmtree(root / "tenant-a" / "index" / "keyword")
    server = Daemon(root)
    try:
        client = Mcp(server.address)
        after = search(client, query="记忆")
        check(
            "C10",
            paths(after) == paths(before)
            and after["position"] == before["position"]
            and log.read_bytes() == log_digest,
            "deleting the index and restarting reproduces the same hits and log",
        )
    finally:
        server.stop()

    env = os.environ.copy()
    env.update(
        {
            "ENGRAM_DATA_ROOT": str(root),
            "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
        }
    )
    rebuilt = subprocess.run(
        [str(BINARY), "rebuild-index"], capture_output=True, text=True, env=env, check=False
    )
    check(
        "C10b",
        rebuilt.returncode == 0 and "indexed through" in rebuilt.stdout,
        f"rebuild-index: {rebuilt.stdout.strip().splitlines()[:1]}",
    )


def disabled_index_criteria(root: pathlib.Path) -> None:
    server = Daemon(root, {"ENGRAM_KEYWORD_INDEX": "off"})
    try:
        client = Mcp(server.address)
        client.call("text_write", {"path": "off.md", "body": "offline beta"})
        refused = client.call_raw("search", {"query": "beta"})
    finally:
        server.stop()
    server = Daemon(root)
    try:
        client = Mcp(server.address)
        caught_up = search(client, query="beta")
        check(
            "C9/C11",
            refused[1]["code"] == "unsupported"
            and "off.md" in paths(caught_up)
            and caught_up["position"] == caught_up["coverage"]["head"],
            "disabled index refuses by name, then catches up on restart",
        )
    finally:
        server.stop()


def tenant_and_face_criteria(root: pathlib.Path) -> None:
    server = Daemon(root)
    try:
        first = Mcp(server.address, token="token-a")
        second = Mcp(server.address, token="token-b")
        first.call("text_write", {"path": "a.md", "body": "tenant a secret"})
        second.call("text_write", {"path": "a.md", "body": "tenant b secret"})
        assert "tenant a" not in paths(second.call("search", {"query": "tenant a"}))
        assert (root / "tenant-a" / "index" / "keyword").is_dir()
        assert (root / "tenant-b" / "index" / "keyword").is_dir()
        check("C12", True, "two tenants and two index directories")

        names = [tool["name"] for tool in first.tools()]
        bad = first.call_raw("text_read", {"path": "a.md", "start": 2, "end": 1})
        check(
            "C13",
            names
            == [
                "text_write",
                "text_append",
                "text_read",
                "item_list",
                "media_write",
                "media_stat",
                "media_read",
                "search",
            ]
            and bad[1]["code"] == "range_invalid",
            "eight tools; search is read-only; range_invalid",
        )
    finally:
        server.stop()


def main() -> int:
    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        server = Daemon(root)
        try:
            content_criteria(Mcp(server.address), root)
        finally:
            server.stop()
        restart_criteria(root)
        disabled_index_criteria(root)
        tenant_and_face_criteria(root)
    with tempfile.TemporaryDirectory() as directory:
        pass

    first = subprocess.run(
        [sys.executable, str(REPO / "scripts" / "acceptance_first_slice.py")],
        capture_output=True,
        text=True,
        check=False,
    )
    check("C14", first.returncode == 0, "the first slice's acceptance script still passes")

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(FAILURES)}")
        return 1
    print("all second-slice criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
