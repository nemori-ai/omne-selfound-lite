"""Property tests for the heading-slug and anchor rules of check_docs."""

from __future__ import annotations

import importlib.util
from pathlib import Path

from hypothesis import given, strategies as st

SPEC = importlib.util.spec_from_file_location(
    "check_docs", Path(__file__).resolve().parents[2] / "scripts" / "check_docs.py"
)
assert SPEC and SPEC.loader
check_docs = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(check_docs)

HEADING_TEXT = st.text(
    alphabet=st.characters(blacklist_categories=("Cs", "Cc"), blacklist_characters="\n\r"),
    min_size=1,
    max_size=40,
)


def anchors_of(text: str, directory: Path) -> set[str]:
    path = directory / "page.md"
    path.write_text(text, encoding="utf-8")
    return check_docs.anchors(path)


@given(headings=st.lists(HEADING_TEXT, min_size=1, max_size=6, unique=True))
def test_anchor_set_is_exactly_the_deduplicated_slugs(headings: list[str]) -> None:
    import tempfile

    text = "\n".join(f"## {heading}" for heading in headings)
    with tempfile.TemporaryDirectory() as directory:
        found = anchors_of(text, Path(directory))
    expected: set[str] = set()
    seen: dict[str, int] = {}
    for heading in headings:
        base = check_docs.slug(heading)
        count = seen.get(base, 0)
        seen[base] = count + 1
        expected.add(base if count == 0 else f"{base}-{count}")
    assert found == expected


@given(heading=HEADING_TEXT)
def test_slug_has_no_whitespace_and_is_stable(heading: str) -> None:
    once = check_docs.slug(heading)
    assert not any(character.isspace() for character in once)
    assert check_docs.slug(once) == once


def test_headings_inside_fences_do_not_create_anchors() -> None:
    import tempfile

    text = "```\n## not-a-heading\n```\n## real\n"
    with tempfile.TemporaryDirectory() as directory:
        found = anchors_of(text, Path(directory))
    assert found == {"real"}
