"""Unit tests for the commit-attribution rule."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "check_commits", Path(__file__).resolve().parents[2] / "scripts" / "check_commits.py"
)
assert SPEC and SPEC.loader
check_commits = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = check_commits
SPEC.loader.exec_module(check_commits)

SHA = "0123456789abcdef0123456789abcdef01234567"


def commit(message: str, name: str = "A Person", email: str = "person@example.invalid"):
    return check_commits.Commit(SHA, name, email, name, email, message)


def test_provenance_trailers_pass() -> None:
    assert (
        check_commits.violations(commit("docs: x\n\nHarness: claude-code\nAgent-Role: main\n"))
        == []
    )


def test_co_authorship_between_people_passes() -> None:
    message = "docs: x\n\nCo-Authored-By: B Person <b@example.invalid>\n"
    assert check_commits.violations(commit(message)) == []


def test_prose_that_mentions_an_agent_passes() -> None:
    assert check_commits.violations(commit("docs: 说明 Claude 与 Codex 的宿主差异\n")) == []


def test_agent_co_author_is_reported_with_its_line_number() -> None:
    message = "docs: x\n\nCo-Authored-By: Claude Fable <noreply@anthropic.com>\n"
    problems = check_commits.violations(commit(message))
    assert len(problems) == 1
    assert problems[0].startswith(f"commit {SHA[:10]}:3 ")


def test_co_author_matching_is_case_insensitive() -> None:
    assert check_commits.violations(commit("x\n\nco-authored-by: codex <codex@openai.com>\n"))


def test_generated_with_line_is_reported() -> None:
    assert check_commits.violations(commit("x\n\n🤖 Generated with [Claude Code](https://x)\n"))


def test_agent_author_identity_is_reported_for_both_roles() -> None:
    problems = check_commits.violations(commit("x\n", name="Claude", email="noreply@anthropic.com"))
    assert [problem.split(": ")[1] for problem in problems] == [
        "author is an agent",
        "committer is an agent",
    ]


def test_parse_splits_records_and_keeps_multiline_messages() -> None:
    field, record = check_commits.FIELD, check_commits.RECORD
    log = (
        field.join([SHA, "A", "a@x", "A", "a@x", "one\n\nbody\n"])
        + record
        + "\n"
        + field.join(["f" * 40, "B", "b@x", "B", "b@x", "two\n"])
        + record
        + "\n"
    )
    commits = check_commits.parse(log)
    assert [item.sha for item in commits] == [SHA, "f" * 40]
    assert commits[0].message == "one\n\nbody\n"
