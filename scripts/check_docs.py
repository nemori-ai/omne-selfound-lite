#!/usr/bin/env python3
"""Check the repository's documents.

Three checks, each printed as PASS or FAIL:

  links          every relative Markdown link resolves to a file, and every
                 anchor resolves to a heading in that file
  resident-card  the "做事方式" section of AGENTS.md is byte-identical to the
                 card in the pinned pqw-skills submodule
  body-text      design documents carry no dates and no TODO markers

Usage:
    python3 scripts/check_docs.py

Exit code 0 when every check passes, 1 otherwise. A missing submodule fails the
resident-card check instead of skipping it.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SKIPPED_PARTS = {".git", ".lake", "node_modules", "tmp", "out", "vendor", "target", ".venv"}
BODY_ROOTS = ("docs", ".meta_harness/design")
CARD_SOURCE = (
    ROOT / ".meta_harness/agents/vendor/pqw-skills/skills/single-session-dev-flow/resident-card.md"
)
CARD_BEGIN = "<!-- BEGIN:pqw-skills-resident-card -->"
CARD_END = "<!-- END:pqw-skills-resident-card -->"

LINK = re.compile(r"(?<!!)\[[^\]]*\]\(([^)\s]+)\)")
HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")
FENCE = re.compile(r"^\s*(```|~~~)")
DATE = re.compile(r"\b20\d\d-\d\d-\d\d\b")


def markdown_files() -> list[Path]:
    return sorted(
        path
        for path in ROOT.rglob("*.md")
        if not SKIPPED_PARTS.intersection(path.relative_to(ROOT).parts)
    )


def prose_lines(path: Path) -> list[tuple[int, str]]:
    lines = []
    fenced = False
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if FENCE.match(line):
            fenced = not fenced
            continue
        if not fenced:
            lines.append((number, line))
    return lines


def slug(heading: str) -> str:
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    text = text.replace("`", "").strip().lower()
    text = re.sub(r"[^\w\- ]", "", text, flags=re.UNICODE)
    return text.replace(" ", "-")


def anchors(path: Path) -> set[str]:
    seen: dict[str, int] = {}
    found = set()
    for _, line in prose_lines(path):
        match = HEADING.match(line)
        if not match:
            continue
        base = slug(match.group(2))
        count = seen.get(base, 0)
        seen[base] = count + 1
        found.add(base if count == 0 else f"{base}-{count}")
    return found


def check_links(files: list[Path]) -> list[str]:
    problems = []
    for path in files:
        for number, line in prose_lines(path):
            for target in LINK.findall(re.sub(r"`[^`]*`", "", line)):
                if re.match(r"^[a-z][a-z0-9+.-]*:", target):
                    continue
                file_part, _, anchor = target.partition("#")
                destination = path if not file_part else (path.parent / file_part).resolve()
                where = f"{path.relative_to(ROOT)}:{number}"
                if not destination.exists():
                    problems.append(f"{where} links to missing {target}")
                    continue
                if (
                    anchor
                    and destination.is_file()
                    and destination.suffix == ".md"
                    and anchor.lower() not in anchors(destination)
                ):
                    problems.append(f"{where} links to missing anchor {target}")
    return problems


def check_resident_card() -> list[str]:
    if not CARD_SOURCE.exists():
        return [f"{CARD_SOURCE.relative_to(ROOT)} is missing; run git submodule update --init"]
    expected = CARD_SOURCE.read_text(encoding="utf-8").split("\n---\n", 1)[1].strip("\n")
    agents = (ROOT / "AGENTS.md").read_text(encoding="utf-8")
    if CARD_BEGIN not in agents or CARD_END not in agents:
        return ["AGENTS.md has no resident-card markers"]
    actual = agents.split(CARD_BEGIN, 1)[1].split(CARD_END, 1)[0].strip("\n")
    return (
        []
        if actual == expected
        else ["AGENTS.md resident card differs from the pinned resident-card.md"]
    )


def check_body_text(files: list[Path]) -> list[str]:
    problems = []
    for path in files:
        relative = path.relative_to(ROOT).as_posix()
        if not relative.startswith(BODY_ROOTS):
            continue
        for number, line in prose_lines(path):
            if DATE.search(line):
                problems.append(f"{relative}:{number} carries a date")
            if "TODO" in line:
                problems.append(f"{relative}:{number} carries a TODO marker")
    return problems


def main() -> int:
    files = markdown_files()
    checks = {
        "links": check_links(files),
        "resident-card": check_resident_card(),
        "body-text": check_body_text(files),
    }
    failed = False
    for name, problems in checks.items():
        print(f"{'FAIL' if problems else 'PASS'}  {name}")
        for problem in problems:
            print(f"      {problem}")
        failed = failed or bool(problems)
    print(f"documents checked: {len(files)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
