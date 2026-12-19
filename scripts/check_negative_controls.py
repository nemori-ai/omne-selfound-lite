#!/usr/bin/env python3
"""Show that each document and design check fails on a broken copy.

A check that has never been seen red is not evidence. This script copies the
repository to a temporary directory, confirms the unmutated copy passes, then
applies one mutation at a time and requires the named check to fail.

Usage:
    python3 scripts/check_negative_controls.py

Exit code 0 when every mutation turns its check red and the clean copy passes.
A mutation whose target text has moved is reported as a stale control and fails.

The commit-attribution check is controlled the same way: a throwaway git
repository receives one commit per case, and each agent-authored commit must be
rejected while the human-authored one passes.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
IGNORE = shutil.ignore_patterns(".git", ".lake", "target", ".venv", "node_modules", "out")


@dataclass(frozen=True)
class Case:
    name: str
    script: str
    path: str
    mutate: Callable[[str], str]
    label: str


def append(text: str) -> str:
    return text + "\n"


def card(text: str) -> str:
    begin = "<!-- BEGIN:pqw-skills-resident-card -->"
    end = "<!-- END:pqw-skills-resident-card -->"
    head, rest = text.split(begin, 1)
    _, tail = rest.split(end, 1)
    return head + begin + "\n改过\n" + end + tail


def with_module_member(text: str) -> str:
    document = json.loads(text)
    document["server"]["members"].append(
        {"point": "agent.tools", "key": "engram-extra", "module": "index.js"}
    )
    return json.dumps(document, indent=2, ensure_ascii=False) + "\n"


CASES = [
    Case(
        "broken-link",
        "check_docs.py",
        "docs/architecture/README.md",
        lambda text: text + "\n[坏链](missing-page.md)\n",
        "links",
    ),
    Case(
        "broken-anchor",
        "check_docs.py",
        "docs/architecture/README.md",
        lambda text: text + "\n[坏锚点](assurance.md#no-such-anchor)\n",
        "links",
    ),
    Case("changed-card", "check_docs.py", "AGENTS.md", card, "resident-card"),
    Case(
        "date-in-body",
        "check_docs.py",
        "docs/architecture/structure.md",
        lambda text: text + "\n2026-01-01\n",
        "body-text",
    ),
    Case(
        "renamed-heading",
        "check_design.py",
        "docs/domains/evaluation/README.md",
        lambda text: text.replace("## 不变式", "## 不变量", 1),
        "domain-pages",
    ),
    Case(
        "orphan-page",
        "check_design.py",
        "docs/architecture/orphan-page.md",
        lambda text: text,
        "orphan-pages",
    ),
    Case(
        "undeclared-form",
        "check_design.py",
        ".meta_harness/design/ubiquitous_language/README.md",
        lambda text: text.replace("| 语义内核 | 值 |", "| 语义内核 | 流程 |", 1),
        "ul-table",
    ),
    Case(
        "edited-skill-body",
        "check_plugin.py",
        "plugin/harness-lite/skills/engram/SKILL.md",
        lambda text: text.replace("persistent store", "durable store", 1),
        "plugin-text",
    ),
    Case(
        "edited-prompt-section",
        "check_plugin.py",
        "plugin/harness-lite/plugin.json",
        lambda text: text.replace("persistent store", "durable store", 1),
        "plugin-text",
    ),
    Case(
        "member-with-module",
        "check_plugin.py",
        "plugin/harness-lite/plugin.json",
        with_module_member,
        "plugin-members",
    ),
    Case(
        "second-decider",
        "check_access.py",
        "rust/crates/engram-data/src/scope.rs",
        lambda text: text + "\npub fn decide(verb: u8) -> bool {\n    verb == 0\n}\n",
        "access-decision",
    ),
    Case(
        "verbs-as-permission",
        "check_access.py",
        "rust/crates/engram-mcp/src/access.rs",
        lambda text: text + "\nfn writes(verbs: &[u8]) -> bool {\n    verbs.contains(&1)\n}\n",
        "access-decision",
    ),
    Case(
        "grants-from-elsewhere",
        "check_access.py",
        "rust/crates/engramd/src/main.rs",
        lambda text: (
            text + "\nfn everyone() {\n    let _ = engram_access::GrantSet::new([], []);\n}\n"
        ),
        "grant-source",
    ),
    Case(
        "data-on-boundary",
        "check_access.py",
        "rust/crates/engram-data/Cargo.toml",
        lambda text: text.replace(
            "[dependencies]\n", "[dependencies]\nengram-boundary.workspace = true\n", 1
        ),
        "data-without-boundary",
    ),
    Case(
        "aes-gcm-elsewhere",
        "check_access.py",
        "rust/crates/engram-mcp/Cargo.toml",
        lambda text: text.replace(
            "[dependencies]\n", "[dependencies]\naes-gcm.workspace = true\n", 1
        ),
        "cipher-in-data",
    ),
    Case(
        "aes-kw-elsewhere",
        "check_access.py",
        "rust/crates/engram-kernel/Cargo.toml",
        lambda text: text.replace(
            "[dependencies]\n", "[dependencies]\naes-kw.workspace = true\n", 1
        ),
        "cipher-in-data",
    ),
    Case(
        "master-key-elsewhere",
        "check_access.py",
        "rust/crates/engramd/src/main.rs",
        lambda text: (
            text
            + "\nasync fn sealed(master: &dyn engram_data::ports::MasterKeys) {\n"
            + "    let _ = master.wrap(&engram_data::cipher::ContentKey::generate()).await;\n}\n"
        ),
        "master-key-in-data",
    ),
]


HUMAN = ("A Person", "person@example.invalid")
COMMIT_CASES = [
    (
        "human-with-provenance",
        HUMAN,
        "docs: 改一处\n\nHarness: claude-code\nAgent-Role: main\n",
        False,
    ),
    (
        "human-co-author",
        HUMAN,
        "docs: 改一处\n\nCo-Authored-By: B Person <b@example.invalid>\n",
        False,
    ),
    (
        "agent-co-author",
        HUMAN,
        "docs: 改一处\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n",
        True,
    ),
    (
        "generated-with",
        HUMAN,
        "docs: 改一处\n\n🤖 Generated with [Claude Code](https://claude.com)\n",
        True,
    ),
    ("agent-author", ("Codex", "codex@openai.com"), "docs: 改一处\n", True),
]


def commit_controls(tmp: Path) -> bool:
    """Return True when every commit case gets the verdict it must get."""
    passed = True
    for name, (person, email), message, must_fail in COMMIT_CASES:
        repo = tmp / f"commits-{name}"
        repo.mkdir()
        environment = {
            **os.environ,
            "GIT_AUTHOR_NAME": person,
            "GIT_AUTHOR_EMAIL": email,
            "GIT_COMMITTER_NAME": person,
            "GIT_COMMITTER_EMAIL": email,
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_SYSTEM": os.devnull,
        }
        for arguments in (["init", "-q"], ["commit", "-q", "--allow-empty", "-m", message]):
            subprocess.run(["git", "-C", str(repo), *arguments], env=environment, check=True)
        proc = subprocess.run(
            [sys.executable, str(ROOT / "scripts/check_commits.py"), "--repo", str(repo)],
            capture_output=True,
            text=True,
            check=False,
        )
        correct = proc.returncode == (1 if must_fail else 0)
        expectation = "rejected" if must_fail else "accepted"
        print(f"{'PASS' if correct else 'FAIL'}  {name:<20} commit-attribution {expectation}")
        if not correct:
            print(proc.stdout + proc.stderr)
            passed = False
    return passed


def run(tree: Path, script: str) -> tuple[int, str]:
    proc = subprocess.run(
        [sys.executable, str(tree / "scripts" / script)],
        cwd=tree,
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.returncode, proc.stdout + proc.stderr


def prepare(tmp: Path) -> Path:
    tree = tmp / "tree"
    shutil.copytree(ROOT, tree, ignore=IGNORE)
    return tree


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="negative-controls-") as directory:
        tree = prepare(Path(directory))

        clean_ok = True
        for script in ("check_docs.py", "check_design.py", "check_plugin.py", "check_access.py"):
            code, output = run(tree, script)
            print(f"{'PASS' if code == 0 else 'FAIL'}  clean-{script}")
            if code != 0:
                print(output)
                clean_ok = False

        failed = not clean_ok
        for case in CASES:
            target = tree / case.path
            existed = target.exists()
            original = target.read_text(encoding="utf-8") if existed else ""
            mutated = case.mutate(original)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(mutated, encoding="utf-8")
            code, output = run(tree, case.script)
            red = code != 0 and f"FAIL  {case.label}" in output
            print(f"{'PASS' if red else 'FAIL'}  {case.name:<20} {case.label}")
            if not red:
                print(output)
                failed = True
            if existed:
                target.write_text(original, encoding="utf-8")
            else:
                target.unlink(missing_ok=True)
                if target.parent != tree and not any(target.parent.iterdir()):
                    target.parent.rmdir()

        if not commit_controls(Path(directory)):
            failed = True

    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
