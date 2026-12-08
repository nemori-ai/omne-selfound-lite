#!/usr/bin/env python3
"""Check the omne-harness-lite plugin under plugin/harness-lite/.

The plugin and the MCP face mean the same by construction: the plugin holds
no code, only a declaration of the same endpoint and two copies of the session
instructions. Two checks, each printed as PASS or FAIL:

  plugin-members  the manifest is schema 1 and named engram; its members sit
                  only on mcp.endpoints, skill.skills and request-context.prompt
                  and carry no module; the endpoint is the engram one; the
                  package holds plugin.json and the skill directory, no code
  plugin-text     the skill body (after its front matter) and the prompt
                  section's template are byte-identical to
                  contracts/engram/v1/instructions.md, and the section's
                  source digest is that file's sha256

Usage:
    python3 scripts/check_plugin.py

Exit code 0 when both checks pass, 1 otherwise.
"""

from __future__ import annotations

import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PLUGIN = ROOT / "plugin" / "harness-lite"
INSTRUCTIONS = ROOT / "contracts" / "engram" / "v1" / "instructions.md"
POINTS = {"mcp.endpoints", "skill.skills", "request-context.prompt"}
MEMBER_FIELDS = {"point", "key", "data", "directory"}
ENDPOINT = {"name": "engram", "transport": "streamable-http", "auth": "static"}
SKILL_DIRECTORY = "skills/engram"


def manifest() -> dict:
    return json.loads((PLUGIN / "plugin.json").read_text(encoding="utf-8"))


def members_of(document: dict) -> list[dict]:
    members = document.get("server", {}).get("members")
    return members if isinstance(members, list) else []


def check_members() -> list[str]:
    document = manifest()
    problems = []
    if document.get("schema") != 1:
        problems.append(f"schema is {document.get('schema')!r}, not 1")
    if document.get("name") != "engram":
        problems.append(f"name is {document.get('name')!r}; the host publishes it as plugin:engram")
    members = members_of(document)
    if not members:
        problems.append("server.members is missing or empty")
    for index, member in enumerate(members):
        where = f"server.members[{index}]"
        if member.get("point") not in POINTS:
            problems.append(
                f"{where}: point {member.get('point')!r} is not one of {sorted(POINTS)}"
            )
        extra = set(member) - MEMBER_FIELDS
        if extra:
            problems.append(f"{where}: carries {sorted(extra)}; a member is data, never code")
        if member.get("point") == "mcp.endpoints" and member.get("data") != ENDPOINT:
            problems.append(f"{where}: the endpoint is not {ENDPOINT}")
        if member.get("point") == "skill.skills" and member.get("directory") != SKILL_DIRECTORY:
            problems.append(f"{where}: the skill directory is not {SKILL_DIRECTORY}")
    points = sorted(str(member.get("point")) for member in members)
    if points != sorted(POINTS):
        problems.append(
            f"members sit on {points}; expected exactly one on each of {sorted(POINTS)}"
        )
    for path in sorted(PLUGIN.rglob("*")):
        if not path.is_file():
            continue
        relative = path.relative_to(PLUGIN).as_posix()
        if relative != "plugin.json" and not relative.startswith(f"{SKILL_DIRECTORY}/"):
            problems.append(
                f"{relative}: the package holds only plugin.json and {SKILL_DIRECTORY}/"
            )
        if path.suffix in {".js", ".mjs", ".cjs", ".ts", ".py", ".sh"}:
            problems.append(f"{relative}: the plugin carries no code")
    return problems


def skill_body(text: str) -> str | None:
    """The skill file after its front matter, or None when it has none."""
    if not text.startswith("---\n"):
        return None
    end = text.find("\n---\n", 4)
    return None if end == -1 else text[end + len("\n---\n") :]


def check_text() -> list[str]:
    source = INSTRUCTIONS.read_bytes().decode("utf-8")
    problems = []
    skill = (PLUGIN / SKILL_DIRECTORY / "SKILL.md").read_text(encoding="utf-8")
    body = skill_body(skill)
    if body is None:
        problems.append("SKILL.md has no front matter")
    elif body != source:
        problems.append("the SKILL.md body differs from instructions.md")
    if "name: engram\n" not in skill.split("\n---\n", 1)[0]:
        problems.append("the SKILL.md front matter does not name the skill engram")
    sections = [m for m in members_of(manifest()) if m.get("point") == "request-context.prompt"]
    for member in sections:
        data = member.get("data", {})
        if data.get("template") != source:
            problems.append("the prompt section's template differs from instructions.md")
        if "{{" in str(data.get("template")) or data.get("uses") != []:
            problems.append("the prompt section must use no variables")
        digest = "sha256:" + hashlib.sha256(source.encode("utf-8")).hexdigest()
        if data.get("source", {}).get("digest") != digest:
            problems.append(
                "the prompt section's source digest is not the sha256 of instructions.md"
            )
        if data.get("name") != member.get("key"):
            problems.append("the prompt section's name differs from its key")
    return problems


def main() -> int:
    failed = False
    for label, check in (("plugin-members", check_members), ("plugin-text", check_text)):
        try:
            problems = check()
        except (OSError, ValueError) as error:
            problems = [f"cannot read the plugin: {error}"]
        print(f"{'FAIL' if problems else 'PASS'}  {label}")
        for problem in problems:
            print(f"      {problem}")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
