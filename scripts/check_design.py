#!/usr/bin/env python3
"""Check the shape of the design documents.

Four checks, each printed as PASS or FAIL:

  domain-pages   every domain page carries exactly the six fixed headings, in
                 order
  agents-sections the required sections of AGENTS.md are present and ordered
  orphan-pages   every Markdown file under docs/ is linked from somewhere
                 outside itself
  ul-table       every ubiquitous-language row has four cells, its form is one
                 of the four declared ones, and no term appears twice

Usage:
    python3 scripts/check_design.py

Exit code 0 when every check passes, 1 otherwise.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SKIPPED_PARTS = {".git", ".lake", "node_modules", "tmp", "out", "vendor", "target", ".venv"}

DOMAIN_HEADINGS = ["总体架构", "领域边界", "心智模型", "应然设计", "原则与约束", "不变式"]
AGENTS_SECTIONS = [
    "项目心智模型",
    "系统的最简模型",
    "心智模型要点",
    "做事方式",
    "知识放哪",
    "研发流程",
    "研发品味",
    "pqw-skills 接入",
    "信息权威与演进边界",
    "署名与分支",
    "按任务展开",
]
UL_FORMS = {"值", "聚合", "过程", "范畴"}

HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")
FENCE = re.compile(r"^\s*(```|~~~)")
LINK = re.compile(r"(?<!!)\[[^\]]*\]\(([^)\s]+)\)")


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


def headings(path: Path) -> list[tuple[int, str]]:
    found = []
    for _, line in prose_lines(path):
        match = HEADING.match(line)
        if match:
            found.append((len(match.group(1)), match.group(2)))
    return found


def markdown_files(root: Path) -> list[Path]:
    return sorted(
        path
        for path in root.rglob("*.md")
        if not SKIPPED_PARTS.intersection(path.relative_to(root).parts)
    )


def check_domain_pages(root: Path) -> list[str]:
    problems = []
    pages = sorted(root.glob("docs/domains/*/README.md"))
    if not pages:
        return ["no domain page found under docs/domains/"]
    for page in pages:
        relative = page.relative_to(root).as_posix()
        found = [text for level, text in headings(page) if level == 2]
        if found != DOMAIN_HEADINGS:
            problems.append(f"{relative} headings are {found!r}, expected {DOMAIN_HEADINGS!r}")
    return problems


def check_agents_sections(root: Path) -> list[str]:
    path = root / "AGENTS.md"
    if not path.exists():
        return ["AGENTS.md is missing"]
    found = [text for level, text in headings(path) if level == 2]
    problems = []
    position = 0
    for section in AGENTS_SECTIONS:
        if section not in found:
            problems.append(f"AGENTS.md has no section {section!r}")
            continue
        index = found.index(section)
        if index < position:
            problems.append(f"AGENTS.md section {section!r} is out of order")
        position = index
    return problems


def check_orphan_pages(root: Path) -> list[str]:
    all_files = markdown_files(root)
    linked: set[Path] = set()
    for source in all_files:
        for _, line in prose_lines(source):
            for target in LINK.findall(re.sub(r"`[^`]*`", "", line)):
                if re.match(r"^[a-z][a-z0-9+.-]*:", target):
                    continue
                file_part = target.partition("#")[0]
                if file_part:
                    linked.add((source.parent / file_part).resolve())
    problems = []
    for page in all_files:
        if not page.relative_to(root).as_posix().startswith("docs/"):
            continue
        if page.name == "README.md" and page.parent == root / "docs":
            continue
        if page.resolve() not in linked:
            problems.append(f"{page.relative_to(root).as_posix()} is linked from nowhere")
    return problems


def check_ul_table(root: Path) -> list[str]:
    path = root / ".meta_harness/design/ubiquitous_language/README.md"
    if not path.exists():
        return ["the ubiquitous-language page is missing"]
    problems = []
    terms: set[str] = set()
    for number, line in prose_lines(path):
        stripped = line.strip()
        if not stripped.startswith("|") or set(stripped) <= {"|", "-", " "}:
            continue
        cells = [cell.strip() for cell in stripped.strip("|").split("|")]
        if cells and cells[0] == "词":
            continue
        if len(cells) != 4:
            problems.append(
                f"{path.relative_to(root).as_posix()}:{number} has {len(cells)} cells, expected 4"
            )
            continue
        term, _, domain, form = cells
        if form not in UL_FORMS:
            problems.append(
                f"{path.relative_to(root).as_posix()}:{number} form {form!r} is not declared"
            )
        if term in terms:
            problems.append(
                f"{path.relative_to(root).as_posix()}:{number} repeats the term {term!r}"
            )
        terms.add(term)
        if not domain:
            problems.append(f"{path.relative_to(root).as_posix()}:{number} has no domain")
    if not terms:
        problems.append("the ubiquitous-language table has no rows")
    return problems


def check(root: Path) -> dict[str, list[str]]:
    return {
        "domain-pages": check_domain_pages(root),
        "agents-sections": check_agents_sections(root),
        "orphan-pages": check_orphan_pages(root),
        "ul-table": check_ul_table(root),
    }


def main() -> int:
    checks = check(ROOT)
    failed = False
    for name, problems in checks.items():
        print(f"{'FAIL' if problems else 'PASS'}  {name}")
        for problem in problems:
            print(f"      {problem}")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
