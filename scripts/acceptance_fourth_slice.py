#!/usr/bin/env python3
"""End-to-end acceptance for the fourth run: derivation and lineage.

Starts the real daemon in temporary directories and proves C2 through C13 of
the run's spec over the real MCP face and content endpoint, including the
three restarts of C10 and the data directory the third run's program wrote.
C16 runs the first three runs' acceptance scripts unchanged. Each criterion
prints one PASS/FAIL line with the evidence that decided it; a criterion
whose call is refused counts as FAIL with the refusal as evidence, so one
missing capability does not hide the others. Exit code 0 only when every
criterion passes.

Usage:
    python3 scripts/acceptance_fourth_slice.py
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import TOOLS, Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

THIRD_RUN = REPO / "tests" / "e2e" / "fixtures" / "third-slice-data"
FAILURES: list[str] = []


def check(name: str, condition: bool, detail: str) -> None:
    print(f"{name:<4} {'PASS' if condition else 'FAIL'}  {detail}")
    if not condition:
        FAILURES.append(name)


def criterion(name: str, body: Callable[[], tuple[bool, str]]) -> None:
    """Run one criterion; an unexpected refusal or error is its evidence."""
    try:
        condition, detail = body()
    except (AssertionError, KeyError, IndexError, TypeError, ValueError) as error:
        condition, detail = False, f"{type(error).__name__}: {error}"
    check(name, condition, detail)


def digest_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def put_bytes(daemon: Daemon, data: bytes) -> None:
    import http.client

    host, port = daemon.address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=10)
    connection.request(
        "PUT",
        f"/content/{digest_of(data)}",
        body=data,
        headers={"Authorization": "Bearer token-a"},
    )
    response = connection.getresponse()
    response.read()
    connection.close()
    assert response.status in (200, 201, 204), response.status


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def write(client: Mcp, path: str, body: str, derived_from: dict | None = None, **extra) -> dict:
    arguments = {"path": path, "body": body, **extra}
    if derived_from is not None:
        arguments["derived_from"] = derived_from
    return client.call("text_write", arguments)


def register(daemon: Daemon, client: Mcp, path: str, data: bytes) -> dict:
    put_bytes(daemon, data)
    arguments = {
        "path": path,
        "media_type": "audio/wav",
        "size": len(data),
        "digest": digest_of(data),
    }
    return applied(client.call("media_write", arguments))


def claim(*sources: dict, kind: str = "summary") -> dict:
    return {"kind": kind, "processor": "agent-a", "sources": list(sources)}


def cite(receipt: dict, version: int | None = None, **extra) -> dict:
    return {"item_id": receipt["item_id"], "version": version or receipt["version"], **extra}


def refusal(client: Mcp, tool: str, arguments: dict) -> str:
    """The code a refused call answers with, whether the face or the kernel refused it."""
    is_error, payload = client.call_raw(tool, arguments)
    if is_error:
        return payload["code"]
    if payload.get("outcome") != "rejected":
        return f"not refused: {payload.get('outcome')}"
    return payload["violations"][0]["code"]


def lineage(client: Mcp, direction: str, **address) -> dict:
    result = client.call("item_lineage", {"direction": direction, **address})
    assert result["outcome"] == "served", result
    return result


def search(client: Mcp, query: str, **extra) -> dict:
    result = client.call("search", {"query": query, **extra})
    assert result["outcome"] == "served", result
    return result


def log_bytes(root: pathlib.Path) -> bytes:
    path = root / "tenant-a" / "log.jsonl"
    return path.read_bytes() if path.exists() else b""


def write_criteria(daemon: Daemon, root: pathlib.Path) -> None:
    client = Mcp(daemon.address)

    def c2() -> tuple[bool, str]:
        note = applied(write(client, "c2/source.md", "the harbor at dawn"))
        clip = register(daemon, client, "c2/clip.wav", b"RIFF....WAVEfmt c2")
        sources = (
            cite(note, range={"unit": "bytes", "start": 4, "end": 9}),
            cite(clip, range={"unit": "ms", "start": 0, "end": 1500}),
        )
        applied(
            write(client, "c2/derived.md", "dawn at the harbor", claim(*sources, kind="transcript"))
        )
        read = client.call("text_read", {"path": "c2/derived.md"})
        rows = lineage(client, "sources", path="c2/derived.md")["sources"]
        seen = [
            (r["kind"], r["processor"], r["item_id"], r["version"], r["range"], r["state"])
            for r in rows
        ]
        expected = [
            ("transcript", "agent-a", note["item_id"], 1, sources[0]["range"], "current"),
            ("transcript", "agent-a", clip["item_id"], 1, sources[1]["range"], "current"),
        ]
        ok = read["origin"] == "derived" and read["sources_total"] == 2 and seen == expected
        return (
            ok,
            f"origin {read['origin']}, sources_total {read['sources_total']}, rows {len(rows)}",
        )

    criterion("C2", c2)

    def c3() -> tuple[bool, str]:
        text = applied(write(client, "c3/source.md", "héllo wörld, version one"))
        applied(write(client, "c3/source.md", "v2"))
        media = register(daemon, client, "c3/clip.wav", b"0123456789")
        gone = applied(write(client, "c3/gone.md", "soon deleted"))
        applied(client.call("item_delete", {"path": "c3/gone.md"}))
        cases = [
            ({"item_id": "no-such-item", "version": 1}, "source_not_found"),
            (cite(text, 3), "source_not_found"),
            (cite(gone, 2), "source_not_found"),
            (cite(text, 1, range={"unit": "bytes", "start": 0, "end": 99}), "range_invalid"),
            (cite(text, 1, range={"unit": "bytes", "start": 2, "end": 4}), "range_invalid"),
            (cite(text, 1, range={"unit": "ms", "start": 0, "end": 1}), "range_invalid"),
            (cite(text, 1, range={"unit": "pages", "start": 0, "end": 0}), "range_invalid"),
            (cite(media, 1, range={"unit": "bytes", "start": 5, "end": 10}), "range_invalid"),
            (cite(text, 1, at={"start": 0, "end": 40}), "range_invalid"),
        ]
        wrong = []
        for source, expected in cases:
            before = log_bytes(root)
            arguments = {"path": "c3/derived.md", "body": "derived", "derived_from": claim(source)}
            got = refusal(client, "text_write", arguments)
            target = client.call("text_read", {"path": "c3/derived.md"})["outcome"]
            if got != expected or log_bytes(root) != before or target != "not_found":
                wrong.append((source, got, target))
        empty = refusal(
            client, "text_write", {"path": "c3/derived.md", "body": "x", "derived_from": claim()}
        )
        ok = not wrong and empty == "invalid_request"
        return ok, f"{len(cases)} refusals, wrong {wrong}; empty sources {empty}"

    criterion("C3", c3)

    def c5() -> tuple[bool, str]:
        source = applied(write(client, "c5/source.md", "source text"))
        first = applied(write(client, "c5/d.md", "abc", claim(cite(source))))
        claimed = claim(cite(source, at={"start": 1, "end": 2}), kind="note")
        applied(
            client.call(
                "text_append", {"path": "c5/d.md", "addition": "def", "derived_from": claimed}
            )
        )
        rows = lineage(client, "sources", path="c5/d.md")["sources"]
        appended = [(r["kind"], r.get("span"), r.get("at")) for r in rows]
        applied(client.call("text_append", {"path": "c5/d.md", "addition": "g"}))
        kept = lineage(client, "sources", path="c5/d.md")["sources"]
        applied(client.call("item_move", {"from": "c5/d.md", "to": "c5/e.md"}))
        moved = lineage(client, "sources", path="c5/e.md")["sources"]
        applied(write(client, "c5/e.md", "plain"))
        plain = lineage(client, "sources", path="c5/e.md")
        before = lineage(client, "sources", item_id=first["item_id"], version=4)["sources"]
        ok = (
            appended
            == [
                ("summary", {"start": 0, "end": 2}, None),
                ("note", {"start": 3, "end": 5}, {"start": 4, "end": 5}),
            ]
            and kept == rows
            and moved == rows
            and plain["origin"] == "original"
            and plain["sources"] == []
            and before == rows
        )
        return (
            ok,
            f"records {appended}; after overwrite origin {plain['origin']}, "
            f"version 4 keeps {len(before)}",
        )

    criterion("C5", c5)

    def c6() -> tuple[bool, str]:
        rewritten = applied(write(client, "c6/rewritten.md", "first take"))
        moved = applied(write(client, "c6/moved.md", "will move"))
        deleted = applied(write(client, "c6/deleted.md", "will go"))
        derived = applied(
            write(client, "c6/d.md", "x", claim(cite(rewritten), cite(moved), cite(deleted)))
        )
        applied(write(client, "c6/rewritten.md", "second take"))
        applied(client.call("item_move", {"from": "c6/moved.md", "to": "c6/archive/moved.md"}))
        applied(client.call("item_delete", {"path": "c6/deleted.md"}))
        rows = lineage(client, "sources", path="c6/d.md")["sources"]
        states = [(r["state"], r["latest_version"]) for r in rows]
        old = client.call("text_read", {"item_id": deleted["item_id"], "version": 1})["item"][
            "body"
        ]
        version = client.call("text_read", {"path": "c6/d.md"})["item"]["version"]
        ok = (
            states == [("stale", 2), ("current", 2), ("source_deleted", 2)]
            and rows[1].get("source_path") == "c6/archive/moved.md"
            and old == "will go"
            and version == derived["version"]
        )
        return ok, f"states {states}; cited text {old!r}; derived version {version}"

    criterion("C6", c6)

    def c7() -> tuple[bool, str]:
        source = applied(write(client, "c7/source.md", "one"))
        applied(write(client, "c7/source.md", "two"))
        a = applied(write(client, "c7/a.md", "x", claim(cite(source, 1))))
        b = applied(write(client, "c7/b.md", "x", claim(cite(source, 2), kind="transcript")))
        c = applied(write(client, "c7/c.md", "x", claim(cite(source, 2))))
        rows = lineage(client, "derived", item_id=source["item_id"])["derived"]
        found = {r["item_id"]: (r["kind"], r["processor"], r["state"]) for r in rows}
        at_one = [
            r["item_id"]
            for r in lineage(client, "derived", item_id=source["item_id"], version=1)["derived"]
        ]
        applied(write(client, "c7/b.md", "plain now"))
        applied(client.call("item_delete", {"path": "c7/c.md"}))
        left = [
            r["item_id"] for r in lineage(client, "derived", item_id=source["item_id"])["derived"]
        ]
        applied(client.call("item_delete", {"path": "c7/source.md"}))
        gone = [
            (r["item_id"], r["state"])
            for r in lineage(client, "derived", item_id=source["item_id"])["derived"]
        ]
        for n in range(6):
            applied(write(client, f"c7/p{n}.md", "x", claim(cite(a))))
        seen, cursor, total = [], None, None
        while True:
            arguments = {"item_id": a["item_id"], "limit": 4}
            if cursor:
                arguments["cursor"] = cursor
            page = lineage(client, "derived", **arguments)
            seen += [r["item_id"] for r in page["derived"]]
            total, cursor = page["total"], page.get("next")
            if cursor is None:
                break
        ok = (
            set(found) == {a["item_id"], b["item_id"], c["item_id"]}
            and found[a["item_id"]][2] == "stale"
            and found[b["item_id"]] == ("transcript", "agent-a", "current")
            and at_one == [a["item_id"]]
            and left == [a["item_id"]]
            and gone == [(a["item_id"], "source_deleted")]
            and len(seen) == len(set(seen)) == total == 6
        )
        return (
            ok,
            f"{len(rows)} citers, at v1 {len(at_one)}, after drop-outs {len(left)}, "
            f"paged {len(seen)}/{total}",
        )

    criterion("C7", c7)

    def c8() -> tuple[bool, str]:
        audio = register(daemon, client, "c8/talk.wav", b"RIFF....WAVEfmt " + bytes(64))
        body = "Opening remarks.\n\nThe lighthouse keeper spoke.\n\nClosing words."
        second = body.index("The lighthouse")
        third = body.index("Closing")
        stretches = [(0, second - 3), (second, third - 3), (third, len(body) - 1)]
        times = [(0, 4999), (5000, 9999), (10000, 14999)]
        sources = [
            cite(
                audio,
                range={"unit": "ms", "start": ms[0], "end": ms[1]},
                at={"start": at[0], "end": at[1]},
            )
            for at, ms in [(stretches[index], times[index]) for index in range(3)]
        ]
        transcript = applied(write(client, "c8/talk.md", body, claim(*sources, kind="transcript")))
        applied(write(client, "c8/plain.md", "a lighthouse in plain words"))
        verdicts = []
        for mode in ("keyword", "literal"):
            hits = search(client, "lighthouse", mode=mode, prefix="c8/")["hits"]
            on = [h for h in hits if h["item_id"] == transcript["item_id"]]
            plain = [h for h in hits if h["path"] == "c8/plain.md"]
            cited = on[0]["derived_from"] if on else None
            verdicts.append(
                len(on) == 1
                and on[0]["version"] == transcript["version"]
                and cited is not None
                and cited["total"] == 1
                and cited["sources"][0]["item_id"] == audio["item_id"]
                and cited["sources"][0]["range"] == {"unit": "ms", "start": 5000, "end": 9999}
                and cited["sources"][0]["state"] == "current"
                and bool(plain)
                and "derived_from" not in plain[0]
            )
        return all(verdicts), f"keyword {verdicts[0]}, literal {verdicts[1]}"

    criterion("C8", c8)

    def c9() -> tuple[bool, str]:
        source = applied(write(client, "c9/source.md", "source"))
        for n in range(3):
            applied(write(client, f"c9/o{n}.md", f"anchorage note {n}"))
        for n in range(2):
            applied(write(client, f"c9/d{n}.md", f"anchorage summary {n}", claim(cite(source))))

        def totals(mode: str) -> list[int]:
            counted = []
            for origin in (None, "original", "derived"):
                extra = {"origin": origin} if origin else {}
                counted.append(
                    search(client, "anchorage", mode=mode, prefix="c9/", **extra)["total"]
                )
            return counted

        before = {mode: totals(mode) for mode in ("keyword", "literal")}
        applied(write(client, "c9/d0.md", "anchorage summary, rewritten plainly"))
        after = {mode: totals(mode) for mode in ("keyword", "literal")}
        ok = all(before[m] == [5, 3, 2] and after[m] == [5, 4, 1] for m in before)
        return ok, f"before {before}; after a plain overwrite {after}"

    criterion("C9", c9)

    def c11() -> tuple[bool, str]:
        source = applied(write(client, "c11/source.md", "one"))
        applied(write(client, "c11/source.md", "two"))
        receipt = applied(
            write(client, "c11/d.md", "x", claim(cite(source, 1)), operation_id="op-c11")
        )
        before = log_bytes(root)
        again = write(client, "c11/d.md", "x", claim(cite(source, 1)), operation_id="op-c11")
        changed = write(client, "c11/d.md", "x", claim(cite(source, 2)), operation_id="op-c11")
        ok = (
            again["outcome"] == "replayed"
            and again["receipt"] == receipt
            and changed["outcome"] == "conflict"
            and log_bytes(root) == before
        )
        return ok, f"same request {again['outcome']}, changed citation {changed['outcome']}"

    criterion("C11", c11)

    def c12() -> tuple[bool, str]:
        a_note = applied(write(client, "c12/a.md", "tenant a"))
        b = Mcp(daemon.address, token="token-b")
        foreign = b.call(
            "text_write", {"path": "c12/b.md", "body": "x", "derived_from": claim(cite(a_note))}
        )
        unknown = b.call(
            "text_write",
            {
                "path": "c12/b.md",
                "body": "x",
                "derived_from": claim({"item_id": "never-minted", "version": 1}),
            },
        )
        same = foreign["violations"][0]["code"] == unknown["violations"][0][
            "code"
        ] == "source_not_found" and foreign["violations"][0]["message"].replace(
            a_note["item_id"], "ID"
        ) == unknown["violations"][0]["message"].replace("never-minted", "ID")
        other = b.call("item_lineage", {"direction": "sources", "item_id": a_note["item_id"]})[
            "outcome"
        ]
        derived = applied(
            write(client, "c12/d.md", "x", {**claim(cite(a_note)), "processor": "ocr-engine-9"})
        )
        reader = Mcp(daemon.address, token="token-a-read")
        rows = reader.call("item_lineage", {"direction": "sources", "item_id": derived["item_id"]})
        history = client.call("item_history", {"item_id": derived["item_id"]})
        initiators = {entry["initiated_by"] for entry in history["entries"]}
        ok = (
            same
            and other == "not_found"
            and rows["outcome"] == "served"
            and rows["sources"][0]["processor"] == "ocr-engine-9"
            and initiators == {"agent-a"}
        )
        return (
            ok,
            f"foreign answered as unknown {same}; B's lineage {other}; initiators {initiators}",
        )

    criterion("C12", c12)

    def c13() -> tuple[bool, str]:
        tools = {tool["name"]: tool for tool in client.tools()}
        generated = subprocess.run(
            [
                "cargo",
                "run",
                "--quiet",
                "--manifest-path",
                str(REPO / "rust" / "Cargo.toml"),
                "-p",
                "contract-gen",
                "--",
                "--check",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        write_text = tools["text_write"]["description"]
        lineage_text = tools["item_lineage"]["description"]
        ok = (
            list(tools) == TOOLS
            and len(tools) == 24
            and generated.returncode == 0
            and "does not verify it" in write_text
            and "clears its provenance" in write_text
            and all(state in lineage_text for state in ("current:", "stale:", "source_deleted:"))
        )
        return ok, f"{len(tools)} tools; contract-gen --check exit {generated.returncode}"

    criterion("C13", c13)


def limit_criterion(root: pathlib.Path) -> None:
    server = Daemon(root, extra_env={"ENGRAM_SOURCES_PER_ITEM": "4"})
    try:
        client = Mcp(server.address)

        def c4() -> tuple[bool, str]:
            source = applied(write(client, "c4/source.md", "source"))
            four = write(client, "c4/four.md", "x", claim(*[cite(source)] * 4))["outcome"]
            five = refusal(
                client,
                "text_write",
                {"path": "c4/five.md", "body": "x", "derived_from": claim(*[cite(source)] * 5)},
            )
            three = applied(write(client, "c4/three.md", "abc", claim(*[cite(source)] * 3)))
            before = log_bytes(root)
            append = refusal(
                client,
                "text_append",
                {
                    "path": "c4/three.md",
                    "addition": "de",
                    "derived_from": claim(*[cite(source)] * 2),
                },
            )
            item = client.call("text_read", {"path": "c4/three.md"})["item"]
            ok = (
                four == "applied"
                and five == "too_many_sources"
                and append == "too_many_sources"
                and log_bytes(root) == before
                and (item["body"], item["version"]) == ("abc", three["version"])
            )
            return ok, f"four {four}, five {five}, three plus two {append}"

        criterion("C4", c4)
    finally:
        server.stop()


def fold_criterion(root: pathlib.Path) -> None:
    """C10: the same lineage after a lost snapshot, an older snapshot format,
    and from the data directory the third run's program wrote."""

    def observe(client: Mcp, source: dict, derived: dict) -> list:
        return [
            lineage(client, "sources", item_id=derived["item_id"]),
            lineage(client, "derived", item_id=source["item_id"]),
            client.call("text_read", {"item_id": derived["item_id"]}),
        ]

    def restart(source: dict, derived: dict) -> list:
        server = Daemon(root)
        try:
            return observe(Mcp(server.address), source, derived)
        finally:
            server.stop()

    def c10() -> tuple[bool, str]:
        server = Daemon(root)
        try:
            client = Mcp(server.address)
            source = applied(write(client, "c10/source.md", "first"))
            applied(write(client, "c10/source.md", "second"))
            derived = applied(write(client, "c10/d.md", "x", claim(cite(source, 1))))
            before = observe(client, source, derived)
        finally:
            server.stop()
        log = log_bytes(root)
        snapshot = root / "tenant-a" / "state.json"
        snapshot.unlink()
        lost = restart(source, derived) == before
        state = json.loads(snapshot.read_text())
        state["format"] = 2
        snapshot.write_text(json.dumps(state))
        older = restart(source, derived) == before
        same_log = log_bytes(root) == log

        third = root.parent / "third-run"
        shutil.copytree(THIRD_RUN / "data", third)
        third_log = (third / "tenant-a" / "log.jsonl").read_bytes()
        meta = third / "tenant-a" / "index" / "keyword" / "meta.json"
        old_rule = "passages-v1" in json.loads(meta.read_text())["payload"]
        server = Daemon(third)
        try:
            client = Mcp(server.address)
            alpha = client.call("text_read", {"path": "notes/alpha.md"})
            listed = client.call("item_list", {"prefix": ""})["items"]
            found = search(client, "harbor")
        finally:
            server.stop()
        upgraded = (
            alpha["item"]["body"]
            == "Alpha note about the harbor, revised. The tide table is attached."
            and alpha["origin"] == "original"
            and {item["origin"] for item in listed} == {"original"}
            and found["total"] >= 1
            and found["coverage"]["readiness"] == "ready"
            and old_rule
            and "passages-v2" in json.loads(meta.read_text())["payload"]
            and (third / "tenant-a" / "log.jsonl").read_bytes() == third_log
        )
        ok = lost and older and same_log and upgraded
        return (
            ok,
            f"lost snapshot {lost}; format 2 {older}; log unchanged {same_log}; "
            f"third run's directory {upgraded}",
        )

    criterion("C10", c10)


def third_run_replay_criterion(root: pathlib.Path) -> None:
    """C11's other half: the third run's operation ids replay on this program."""
    data = root / "data"
    shutil.copytree(THIRD_RUN / "data", data)
    calls = json.loads((THIRD_RUN / "calls.json").read_text())
    before = (data / "tenant-a" / "log.jsonl").read_bytes()
    server = Daemon(data)
    try:

        def c11_old() -> tuple[bool, str]:
            writes = [call for call in calls if "operation_id" in call["arguments"]]
            outcomes = []
            for call in writes:
                reply = Mcp(server.address, token=call["token"]).call(
                    call["tool"], call["arguments"]
                )
                outcomes.append(
                    reply["outcome"] == "replayed" and reply["receipt"] == call["reply"]["receipt"]
                )
            return all(outcomes) and len(
                outcomes
            ) == 9, f"{sum(outcomes)} of {len(outcomes)} replayed"

        criterion("C11", c11_old)
    finally:
        server.stop()
    check(
        "C11",
        (data / "tenant-a" / "log.jsonl").read_bytes() == before,
        "third run's log unchanged by replays",
    )


def main() -> int:
    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        server = Daemon(root)
        try:
            write_criteria(server, root)
        finally:
            server.stop()
    with tempfile.TemporaryDirectory() as directory:
        limit_criterion(pathlib.Path(directory))
    with tempfile.TemporaryDirectory() as directory:
        fold_criterion(pathlib.Path(directory) / "data")
    with tempfile.TemporaryDirectory() as directory:
        third_run_replay_criterion(pathlib.Path(directory))

    earlier = []
    for script in (
        "acceptance_first_slice.py",
        "acceptance_second_slice.py",
        "acceptance_third_slice.py",
    ):
        run = subprocess.run(
            [sys.executable, str(REPO / "scripts" / script)],
            capture_output=True,
            text=True,
            check=False,
        )
        earlier.append((script, run.returncode))
    check("C16", all(code == 0 for _, code in earlier), f"earlier acceptance scripts: {earlier}")

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(sorted(set(FAILURES)))}")
        return 1
    print("all fourth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
