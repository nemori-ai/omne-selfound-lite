"""Unit tests for the design-document checks, run against temporary trees."""

from __future__ import annotations

import importlib.util
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "check_design", Path(__file__).resolve().parents[2] / "scripts" / "check_design.py"
)
assert SPEC and SPEC.loader
check_design = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check_design)

HEADINGS = ["总体架构", "领域边界", "心智模型", "应然设计", "原则与约束", "不变式"]
AGENTS = list(check_design.AGENTS_SECTIONS)


def domain_page(root: Path, headings: list[str]) -> Path:
    path = root / "docs/domains/kernel/README.md"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(f"## {heading}\n\n正文。" for heading in headings), encoding="utf-8")
    return path


def ul_page(root: Path, rows: list[str]) -> Path:
    path = root / ".meta_harness/design/ubiquitous_language/README.md"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        "# 统一语言\n\n| 词 | 定义 | 所属领域 | 形态 |\n| --- | --- | --- | --- |\n"
        + "\n".join(rows)
        + "\n",
        encoding="utf-8",
    )
    return path


def test_domain_page_with_the_six_headings_passes(tmp_path: Path) -> None:
    domain_page(tmp_path, HEADINGS)
    assert check_design.check_domain_pages(tmp_path) == []


def test_domain_page_with_a_renamed_heading_fails(tmp_path: Path) -> None:
    domain_page(tmp_path, ["总体架构", "领域边界", "心智模型", "应然设计", "原则与约束", "不变量"])
    problems = check_design.check_domain_pages(tmp_path)
    assert problems and "不变量" in problems[0]


def test_domain_page_with_reordered_headings_fails(tmp_path: Path) -> None:
    reordered = ["总体架构", "心智模型", "领域边界", "应然设计", "原则与约束", "不变式"]
    domain_page(tmp_path, reordered)
    assert check_design.check_domain_pages(tmp_path)


def test_agents_with_all_sections_in_order_passes(tmp_path: Path) -> None:
    (tmp_path / "AGENTS.md").write_text(
        "\n".join(f"## {section}\n" for section in AGENTS), encoding="utf-8"
    )
    assert check_design.check_agents_sections(tmp_path) == []


def test_agents_missing_a_section_fails(tmp_path: Path) -> None:
    (tmp_path / "AGENTS.md").write_text(
        "\n".join(f"## {section}\n" for section in AGENTS if section != "做事方式"),
        encoding="utf-8",
    )
    problems = check_design.check_agents_sections(tmp_path)
    assert problems and "做事方式" in problems[0]


def test_orphan_page_is_reported_and_linking_clears_it(tmp_path: Path) -> None:
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs/README.md").write_text("# 索引\n", encoding="utf-8")
    (tmp_path / "docs/orphan.md").write_text("# 孤儿\n", encoding="utf-8")
    problems = check_design.check_orphan_pages(tmp_path)
    assert any("orphan.md" in problem for problem in problems)

    (tmp_path / "docs/README.md").write_text("# 索引\n\n[孤儿](orphan.md)\n", encoding="utf-8")
    assert check_design.check_orphan_pages(tmp_path) == []


def test_ul_table_with_declared_forms_passes(tmp_path: Path) -> None:
    ul_page(tmp_path, ["| envelope | 载体 | 语义内核 | 值 |", "| 裁决 | 决定 | 语义内核 | 过程 |"])
    assert check_design.check_ul_table(tmp_path) == []


def test_ul_table_rejects_an_undeclared_form(tmp_path: Path) -> None:
    ul_page(tmp_path, ["| envelope | 载体 | 语义内核 | 流程 |"])
    problems = check_design.check_ul_table(tmp_path)
    assert problems and "流程" in problems[0]


def test_ul_table_rejects_a_repeated_term(tmp_path: Path) -> None:
    ul_page(
        tmp_path, ["| envelope | 载体 | 语义内核 | 值 |", "| envelope | 别名 | 语义内核 | 值 |"]
    )
    problems = check_design.check_ul_table(tmp_path)
    assert problems and "repeats" in problems[0]


def test_ul_table_rejects_a_row_with_the_wrong_cell_count(tmp_path: Path) -> None:
    ul_page(tmp_path, ["| envelope | 载体 | 语义内核 |"])
    problems = check_design.check_ul_table(tmp_path)
    assert problems and "3 cells" in problems[0]
