"""End-to-end tests for structure: declared types, nodes and edges.

Every test drives the real daemon over HTTP on real files, on whichever
storage composition the suite was started with.
"""

from __future__ import annotations

import pytest
from support import TOOLS, Daemon, Mcp, build_binary
from test_media_line import digest_of, put_bytes


@pytest.fixture()
def daemon(tmp_path):
    build_binary()
    server = Daemon(tmp_path)
    yield server
    server.stop()


@pytest.fixture()
def client(daemon):
    return Mcp(daemon.address)


PERSON = {
    "kind": "node",
    "name": "person",
    "fields": [
        {"name": "display", "value": "text", "required": True},
        {"name": "nick", "value": "text"},
    ],
}
COMPONENT = {"kind": "node", "name": "component"}
OWNS = {
    "kind": "edge",
    "name": "owns",
    "fields": [{"name": "since", "value": "time", "required": True}],
    "from": ["person"],
    "to": ["component"],
}


def define(client: Mcp, declaration: dict) -> dict:
    return client.call("type_define", declaration)


def applied(result: dict) -> dict:
    assert result["outcome"] == "applied", result
    return result["receipt"]


def violation(result: dict) -> dict:
    assert result["outcome"] == "rejected", result
    assert len(result["violations"]) == 1, result
    return result["violations"][0]


def types(client: Mcp) -> dict[str, dict]:
    listed = client.call("type_list", {})
    assert listed["outcome"] == "served", listed
    return {entry["name"]: entry for entry in listed["types"]}


def seeded(client: Mcp) -> int:
    """Declare person, component and owns; the schema version they leave."""
    for declaration in (PERSON, COMPONENT, OWNS):
        receipt = applied(define(client, declaration))
    return receipt["schema_version"]


# --- C17: declaring types ---------------------------------------------------------


def test_a_new_type_is_declared_and_listed_with_its_fields_and_ends(client):
    """C17: a declaration is applied, takes one schema version, and the type
    reads back with its fields, its end types by name and a count of 0."""
    person = applied(define(client, PERSON))
    assert person["schema_version"] == 1
    assert person["type"] == {
        "kind": "node",
        "name": "person",
        "fields": [
            {"name": "display", "value": "text", "required": True},
            {"name": "nick", "value": "text", "required": False},
        ],
        "count": 0,
        "builtin": False,
    }
    applied(define(client, COMPONENT))
    owns = applied(define(client, OWNS))
    assert owns["schema_version"] == 3
    assert (owns["type"]["from"], owns["type"]["to"]) == (["person"], ["component"])

    listed = client.call("type_list", {})
    assert listed["schema_version"] == 3
    assert listed["position"] == owns["position"] == 3
    assert [entry["name"] for entry in listed["types"]] == [
        "text",
        "media",
        "component",
        "owns",
        "person",
    ]
    assert listed["types"][3] == owns["type"]
    assert listed["types"][4] == person["type"]


def test_the_two_built_in_types_are_listed_with_their_current_counts(daemon, client):
    """C17: text and media are there without being declared, and count the
    current items: a deleted one no longer counts."""
    before = types(client)
    assert (before["text"]["count"], before["media"]["count"]) == (0, 0)
    assert before["text"] == {
        "kind": "node",
        "name": "text",
        "fields": [],
        "count": 0,
        "builtin": True,
    }
    for name in ("a", "b", "c"):
        client.call("text_write", {"path": f"notes/{name}.md", "body": name})
    body = b"some media bytes"
    put_bytes(daemon, body)
    registered = client.call(
        "media_write",
        {
            "path": "media/m.bin",
            "media_type": "application/octet-stream",
            "size": len(body),
            "digest": digest_of(body),
        },
    )
    assert registered["outcome"] == "applied", registered
    client.call("item_delete", {"path": "notes/c.md"})

    after = types(client)
    assert (after["text"]["count"], after["media"]["count"]) == (2, 1)


def test_each_refusal_of_the_declaration_table_is_named(client):
    """C17: one call per refusing row of the table, each with its own code
    and nothing written."""
    version = seeded(client)
    position = client.call("type_list", {})["position"]
    refusals = [
        # A built-in name.
        ({"kind": "node", "name": "text"}, "type_conflict"),
        ({"kind": "edge", "name": "media", "from": ["text"], "to": ["text"]}, "type_conflict"),
        # A new edge type without both ends, and with an end that is not a node type.
        ({"kind": "edge", "name": "cites", "from": ["person"]}, "invalid_request"),
        (
            {"kind": "edge", "name": "cites", "from": ["person"], "to": ["team"]},
            "type_not_found",
        ),
        (
            {"kind": "edge", "name": "cites", "from": ["owns"], "to": ["person"]},
            "type_not_found",
        ),
        # A node type has no ends.
        (
            {"kind": "node", "name": "team", "from": ["person"], "to": ["person"]},
            "invalid_request",
        ),
        # The name is held by the other kind.
        ({"kind": "edge", "name": "person", "from": ["person"], "to": ["person"]}, "type_conflict"),
        ({"kind": "node", "name": "owns"}, "type_conflict"),
        # Not a relaxation: a new required field, an optional one made required,
        # a field with another value type.
        (
            {
                "kind": "node",
                "name": "person",
                "fields": [{"name": "email", "value": "text", "required": True}],
            },
            "evolution_not_relaxing",
        ),
        (
            {
                "kind": "node",
                "name": "person",
                "fields": [{"name": "nick", "value": "text", "required": True}],
            },
            "evolution_not_relaxing",
        ),
        (
            {"kind": "node", "name": "person", "fields": [{"name": "nick", "value": "integer"}]},
            "evolution_not_relaxing",
        ),
        # A further end type that is not declared.
        ({"kind": "edge", "name": "owns", "to": ["team"]}, "type_not_found"),
        # A field named twice.
        (
            {
                "kind": "node",
                "name": "team",
                "fields": [{"name": "a", "value": "text"}, {"name": "a", "value": "text"}],
            },
            "invalid_request",
        ),
    ]
    for declaration, code in refusals:
        refused = violation(define(client, declaration))
        assert refused["code"] == code, (declaration, refused)
        assert refused["message"], refused
    not_found = violation(
        define(client, {"kind": "edge", "name": "cites", "from": ["person"], "to": ["team"]})
    )
    assert not_found["details"] == {"declared": "component, media, person, text"}

    after = client.call("type_list", {})
    assert (after["schema_version"], after["position"]) == (version, position)
    assert sorted(types(client)) == ["component", "media", "owns", "person", "text"]


def test_a_value_type_outside_the_five_is_refused_at_the_face(client):
    """C17: the contract admits five value types; another is an invalid
    request before anything is judged."""
    is_error, payload = client.call_raw(
        "type_define",
        {"kind": "node", "name": "person", "fields": [{"name": "photo", "value": "blob"}]},
    )
    assert is_error
    assert payload["code"] == "invalid_request"
    assert "person" not in types(client)


def test_relaxations_are_applied_and_keep_what_was_not_mentioned(client):
    """C17: a new optional field, a required field made optional and a
    further end type each take one schema version; nothing else moves."""
    version = seeded(client)

    grown = applied(
        define(
            client,
            {"kind": "node", "name": "person", "fields": [{"name": "email", "value": "text"}]},
        )
    )
    assert grown["schema_version"] == version + 1
    assert [field["name"] for field in grown["type"]["fields"]] == ["display", "nick", "email"]

    relaxed = applied(
        define(
            client,
            {"kind": "node", "name": "person", "fields": [{"name": "display", "value": "text"}]},
        )
    )
    assert relaxed["schema_version"] == version + 2
    assert relaxed["type"]["fields"][0] == {"name": "display", "value": "text", "required": False}

    wider = applied(define(client, {"kind": "edge", "name": "owns", "to": ["text"]}))
    assert wider["schema_version"] == version + 3
    assert (wider["type"]["from"], wider["type"]["to"]) == (["person"], ["component", "text"])
    assert wider["type"]["fields"] == [{"name": "since", "value": "time", "required": True}]


@pytest.mark.data_files
def test_a_declaration_that_brings_nothing_new_is_unchanged_and_writes_nothing(client, tmp_path):
    """C17: the requested state already stands; the reply says so, the
    schema version does not move and the log does not grow."""
    version = seeded(client)
    log = tmp_path / "tenant-a" / "log.jsonl"
    before = log.read_bytes()
    for declaration in (
        PERSON,
        {"kind": "node", "name": "person"},
        {"kind": "node", "name": "person", "fields": [{"name": "nick", "value": "text"}]},
        OWNS,
        {"kind": "edge", "name": "owns"},
    ):
        same = define(client, {**declaration, "operation_id": "again"})
        assert same["outcome"] == "unchanged", same
        assert same["schema_version"] == version
        assert same["position"] == 3
        assert same["type"] == types(client)[declaration["name"]]
    assert log.read_bytes() == before


def test_a_retried_declaration_returns_its_receipt_and_another_request_is_a_conflict(client):
    """C17: an operation id makes a declaration idempotent, and cannot be
    reused for another one."""
    first = define(client, {**PERSON, "operation_id": "declare-person"})
    receipt = applied(first)
    again = define(client, {**PERSON, "operation_id": "declare-person"})
    assert again["outcome"] == "replayed", again
    assert again["receipt"] == receipt

    other = define(client, {**COMPONENT, "operation_id": "declare-person"})
    assert other["outcome"] == "conflict", other
    assert "component" not in types(client)


def test_declared_types_survive_a_restart(tmp_path):
    """C17: types are data in the log; a restarted daemon has them, under
    the same schema version."""
    build_binary()
    first = Daemon(tmp_path)
    try:
        version = seeded(Mcp(first.address))
    finally:
        first.stop()
    second = Daemon(tmp_path)
    try:
        client = Mcp(second.address)
        listed = client.call("type_list", {})
        assert listed["schema_version"] == version
        assert sorted(types(client)) == ["component", "media", "owns", "person", "text"]
        # Numbers are not reused: the next declaration is the next version.
        assert applied(define(client, {"kind": "node", "name": "team"}))["schema_version"] == (
            version + 1
        )
    finally:
        second.stop()


def test_types_are_per_tenant_and_declaring_needs_the_write_verb(daemon):
    """C17: another tenant does not see the types; a reader may list them
    and may not declare one."""
    owner = Mcp(daemon.address, token="token-a")
    applied(define(owner, PERSON))
    other = Mcp(daemon.address, token="token-b")
    assert "person" not in types(other)

    reader = Mcp(daemon.address, token="token-a-read")
    assert "person" in types(reader)
    is_error, payload = reader.call_raw("type_define", COMPONENT)
    assert is_error
    assert payload["code"] == "no_grant"


def test_a_listing_can_wait_for_a_declaration(client):
    """C17: a receipt's position asks for a view that already has the type."""
    receipt = applied(define(client, PERSON))
    assert client.call("type_list", {"at_least": receipt["position"]})["outcome"] == "served"
    ahead = client.call("type_list", {"at_least": receipt["position"] + 5})
    assert ahead == {
        "outcome": "not_caught_up",
        "watermark": receipt["position"],
        "requested": receipt["position"] + 5,
    }


def test_the_face_lists_the_type_tools(client):
    names = [tool["name"] for tool in client.tools()]
    assert names == TOOLS
    assert {"type_define", "type_list"} <= set(names)
