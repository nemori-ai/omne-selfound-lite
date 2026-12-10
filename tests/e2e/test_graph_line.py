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


# --- C18 to C22: writing nodes and edges ------------------------------------------

EDGE_TO_TEXT = {"kind": "edge", "name": "mentions", "from": ["person"], "to": ["text", "person"]}
SINCE = [{"name": "since", "type": "time", "value": "2026-01-02T03:04:05Z"}]


def display(value: str) -> list[dict]:
    return [{"name": "display", "type": "text", "value": value}]


def person(key: str, name: str, **more) -> dict:
    return {"type": "person", "key": key, "fields": display(name), **more}


def owns(owner: str, component: str, **more) -> dict:
    return {
        "type": "owns",
        "from": {"type": "person", "key": owner},
        "to": {"type": "component", "key": component},
        "fields": SINCE,
        **more,
    }


def write(client: Mcp, nodes: list[dict] | None = None, edges: list[dict] | None = None, **more):
    return client.call("graph_write", {"nodes": nodes or [], "edges": edges or [], **more})


def note(client: Mcp, path: str = "notes/owners.md", body: str = "Ada owns billing.") -> dict:
    return applied(client.call("text_write", {"path": path, "body": body}))


def cite(source: dict, **more) -> dict:
    return {
        "kind": "extraction",
        "processor": "agent-a",
        "sources": [{"item_id": source["item_id"], "version": source["version"], **more}],
    }


def head(client: Mcp) -> int:
    return client.call("type_list", {})["position"]


def counts(client: Mcp) -> dict[str, int]:
    return {name: entry["count"] for name, entry in types(client).items()}


def ada_owns_billing(client: Mcp) -> tuple[dict, dict]:
    """A note, the three types, and Ada owning billing, both drawn from the
    note. Returns the note's receipt and the write's."""
    source = note(client)
    seeded(client)
    receipt = applied(
        write(
            client,
            [
                person("ada", "Ada", derived_from=cite(source)),
                {"type": "component", "key": "billing"},
            ],
            [owns("ada", "billing", derived_from=cite(source))],
        )
    )
    return source, receipt


def test_two_nodes_and_an_edge_with_provenance_are_one_record(client):
    """C18: one call, one position, three identifiers; an end may name a
    node written earlier in the same call."""
    source = note(client)
    seeded(client)
    before = head(client)
    receipt = applied(
        write(
            client,
            [
                person("ada", "Ada", derived_from=cite(source)),
                {"type": "component", "key": "billing"},
            ],
            [owns("ada", "billing", derived_from=cite(source))],
        )
    )
    assert receipt["position"] == before + 1 == head(client)
    written = receipt["nodes"] + receipt["edges"]
    assert [entry["version"] for entry in written] == [1, 1, 1]
    assert len({entry["item_id"] for entry in written}) == 3
    assert counts(client) == {"text": 1, "media": 0, "person": 1, "component": 1, "owns": 1}
    # Each element is one item with its own history, all at the one position.
    for entry, kind in zip(written, ["node", "node", "edge"], strict=False):
        history = client.call("item_history", {"item_id": entry["item_id"]})
        assert (history["kind"], history["total"]) == (kind, 1), history
        assert history["entries"][0]["position"] == receipt["position"]
        assert history["entries"][0]["intent"] == "tool:graph_write"


@pytest.mark.data_files
def test_a_structure_write_is_one_line_of_the_log(client, tmp_path):
    """C18: the whole batch is one record."""
    note(client)
    seeded(client)
    log = tmp_path / "tenant-a" / "log.jsonl"
    lines = len(log.read_text().splitlines())
    applied(write(client, [person("ada", "Ada"), person("bob", "Bob")]))
    assert len(log.read_text().splitlines()) == lines + 1


def refusals(source: dict) -> list[tuple[str, dict, str, dict, dict]]:
    """One request per refusal of the write table: a label, the request,
    the code, the element it is about, and what the details must hold. The
    bad element never comes first, so its index is not the default."""
    good = person("zed", "Zed")
    good_edge = owns("ada", "billing")
    nodes = lambda bad: {"nodes": [good, bad], "edges": []}  # noqa: E731
    edges = lambda bad: {"nodes": [], "edges": [good_edge, bad]}  # noqa: E731
    second_node = {"list": "nodes", "index": 1}
    second_edge = {"list": "edges", "index": 1}
    return [
        (
            "an undeclared node type",
            nodes({"type": "persn", "key": "x"}),
            "type_not_found",
            second_node,
            {"declared": "component, person"},
        ),
        (
            "an edge type used as a node type",
            nodes({"type": "owns", "key": "x"}),
            "type_not_found",
            second_node,
            {"declared": "component, person"},
        ),
        (
            "a built-in type used as a node type",
            nodes({"type": "text", "key": "x"}),
            "type_not_found",
            second_node,
            {"declared": "component, person"},
        ),
        (
            "an undeclared edge type",
            edges({**owns("ada", "billing"), "type": "person"}),
            "type_not_found",
            second_edge,
            {"declared": "mentions, owns"},
        ),
        (
            "a node field the type does not declare",
            nodes(
                person("x", "X")
                | {"fields": [*display("X"), {"name": "age", "type": "integer", "value": 3}]}
            ),
            "field_undeclared",
            second_node,
            {"declared": "display, nick"},
        ),
        (
            "an edge field the type does not declare",
            edges(owns("ada", "billing") | {"fields": SINCE + display("X")}),
            "field_undeclared",
            second_edge,
            {"declared": "since"},
        ),
        (
            "a node field of another type",
            nodes(
                {
                    "type": "person",
                    "key": "x",
                    "fields": [{"name": "display", "type": "integer", "value": 3}],
                }
            ),
            "field_type",
            second_node,
            {"expected": "text"},
        ),
        (
            "a time field that is not a timestamp",
            edges(
                owns("ada", "billing")
                | {"fields": [{"name": "since", "type": "time", "value": "yesterday"}]}
            ),
            "field_type",
            second_edge,
            {"expected": "time"},
        ),
        (
            "a node without its required field",
            nodes({"type": "person", "key": "x"}),
            "field_missing",
            second_node,
            {"missing": "display"},
        ),
        (
            "an edge without its required field",
            edges(owns("ada", "billing") | {"fields": []}),
            "field_missing",
            second_edge,
            {"missing": "since"},
        ),
        (
            "an edge from a node that does not exist",
            edges(owns("nobody", "billing")),
            "endpoint_not_found",
            second_edge,
            {"end": "from"},
        ),
        (
            "an edge to an identifier that names nothing",
            edges(owns("ada", "billing") | {"to": {"id": "no-such-item"}}),
            "endpoint_not_found",
            second_edge,
            {"end": "to"},
        ),
        (
            "an edge to a type its declaration does not admit",
            edges(owns("ada", "billing") | {"to": {"type": "person", "key": "ada"}}),
            "endpoint_type",
            second_edge,
            {"end": "to", "admitted": "component"},
        ),
        (
            "an edge from a text, which this type does not admit",
            edges(owns("ada", "billing") | {"from": {"id": source["item_id"]}}),
            "endpoint_type",
            second_edge,
            {"end": "from", "admitted": "person"},
        ),
        (
            "a node citing a version that does not exist",
            nodes(person("x", "X", derived_from=cite({**source, "version": 9}))),
            "source_not_found",
            second_node,
            {},
        ),
        (
            "an edge citing a range outside its source",
            edges(
                owns(
                    "ada",
                    "billing",
                    derived_from=cite(source, range={"unit": "bytes", "start": 0, "end": 999}),
                )
            ),
            "range_invalid",
            second_edge,
            {},
        ),
        (
            "a node whose citation says which part of a body it supports",
            nodes(person("x", "X", derived_from=cite(source, at={"start": 0, "end": 1}))),
            "invalid_request",
            second_node,
            {},
        ),
    ]


def test_each_refusal_of_the_write_table_names_its_element_and_leaves_nothing(client):
    """C18: every refusal has its name, says which element it is about and
    what would have been accepted; the batch's other elements are not
    written, and the log head does not move."""
    source, _ = ada_owns_billing(client)
    applied(define(client, EDGE_TO_TEXT))
    before = (head(client), counts(client))
    for label, request, code, element, details in refusals(source):
        refused = violation(client.call("graph_write", request))
        assert refused["code"] == code, (label, refused)
        assert refused["element"] == element, (label, refused)
        for key, value in details.items():
            assert refused["details"][key] == value, (label, refused)
        assert refused["message"], label
    # `zed` rode along in every refused call and was never written.
    assert (head(client), counts(client)) == before
    fresh = applied(write(client, [person("zed", "Zed")]))
    assert fresh["nodes"][0]["version"] == 1


def test_a_key_outside_its_bounds_is_refused_at_the_face(client):
    """C18: an empty key and one over the limit are invalid requests."""
    seeded(client)
    for key in ("", "k" * 257):
        is_error, payload = client.call_raw(
            "graph_write", {"nodes": [{"type": "component", "key": key}]}
        )
        assert is_error and payload["code"] == "invalid_request", payload
    assert (
        applied(write(client, [{"type": "component", "key": "k" * 256}]))["nodes"][0]["version"]
        == 1
    )


def test_every_bad_element_is_reported_once_in_order(client):
    """C18: a batch with three bad elements gets three violations, each
    about its own element, nodes before edges."""
    ada_owns_billing(client)
    result = client.call(
        "graph_write",
        {
            "nodes": [
                {"type": "persn", "key": "x"},
                person("bob", "Bob"),
                {"type": "person", "key": "cy"},
            ],
            "edges": [owns("nobody", "billing")],
        },
    )
    assert result["outcome"] == "rejected", result
    assert [(entry["code"], entry["element"]) for entry in result["violations"]] == [
        ("type_not_found", {"list": "nodes", "index": 0}),
        ("field_missing", {"list": "nodes", "index": 2}),
        ("endpoint_not_found", {"list": "edges", "index": 0}),
    ]


@pytest.mark.data_files
def test_a_refused_structure_write_leaves_the_log_bytes_alone(client, tmp_path):
    """C18: a refused batch does not touch the log file."""
    source, _ = ada_owns_billing(client)
    log = tmp_path / "tenant-a" / "log.jsonl"
    before = log.read_bytes()
    for _, request, *_ in refusals(source):
        assert client.call("graph_write", request)["outcome"] == "rejected"
    assert log.read_bytes() == before


def test_a_retried_structure_write_returns_its_receipt(client):
    """C18: an operation id makes the batch idempotent and cannot be reused
    for another batch."""
    seeded(client)
    first = applied(write(client, [person("ada", "Ada")], operation_id="write-ada"))
    again = write(client, [person("ada", "Ada")], operation_id="write-ada")
    assert again["outcome"] == "replayed", again
    assert again["receipt"] == first
    other = write(client, [person("bob", "Bob")], operation_id="write-ada")
    assert other["outcome"] == "conflict", other
    assert counts(client)["person"] == 1


def test_an_edge_may_end_at_a_text_named_by_its_identifier(client):
    """C18: an end is any stored item of a type the edge admits."""
    source, _ = ada_owns_billing(client)
    applied(define(client, EDGE_TO_TEXT))
    receipt = applied(
        write(
            client,
            edges=[
                {
                    "type": "mentions",
                    "from": {"type": "person", "key": "ada"},
                    "to": {"id": source["item_id"]},
                }
            ],
        )
    )
    assert receipt["edges"][0]["version"] == 1


def test_writing_an_address_again_is_a_new_version_or_unchanged(client):
    """C19: a type and a key name one node, a type and two ends one edge.
    Another value is that item's next version; the same value changes
    nothing and appends nothing."""
    source, first = ada_owns_billing(client)
    ada, billing = first["nodes"]
    (edge,) = first["edges"]

    same = write(
        client,
        [person("ada", "Ada", derived_from=cite(source)), {"type": "component", "key": "billing"}],
        [owns("ada", "billing", derived_from=cite(source))],
    )
    assert same["outcome"] == "unchanged", same
    assert same["nodes"] == [ada, billing]
    assert same["edges"] == [edge]
    assert same["position"] == first["position"] == head(client)

    # Other fields, or the same fields drawn from somewhere else: version 2.
    renamed = applied(write(client, [person("ada", "Ada L.", derived_from=cite(source))]))
    assert renamed["nodes"] == [{"item_id": ada["item_id"], "version": 2}]
    unsourced = applied(write(client, edges=[owns("ada", "billing")]))
    assert unsourced["edges"] == [{"item_id": edge["item_id"], "version": 2}]
    assert counts(client) == {"text": 1, "media": 0, "person": 1, "component": 1, "owns": 1}

    # A batch that changes one of its two elements writes only that one.
    mixed = applied(
        write(client, [person("ada", "Ada L.", derived_from=cite(source)), person("bob", "Bob")])
    )
    assert mixed["nodes"][0] == {"item_id": ada["item_id"], "version": 2}
    assert mixed["nodes"][1]["version"] == 1
    assert client.call("item_history", {"item_id": ada["item_id"]})["total"] == 2


def test_an_item_that_edges_end_at_cannot_be_deleted(client):
    """C20: deleting a node or a text that a current edge ends at is
    refused with the number of edges and changes nothing; once the edges
    are deleted the deletion goes through."""
    source, first = ada_owns_billing(client)
    applied(define(client, EDGE_TO_TEXT))
    ada, billing = first["nodes"]
    (edge,) = first["edges"]
    mention = applied(
        write(
            client,
            edges=[
                {
                    "type": "mentions",
                    "from": {"type": "person", "key": "ada"},
                    "to": {"id": source["item_id"]},
                }
            ],
        )
    )["edges"][0]
    before = (head(client), counts(client))

    for request, edges in (
        ({"item_id": ada["item_id"]}, "2"),
        ({"item_id": billing["item_id"]}, "1"),
        ({"path": "notes/owners.md"}, "1"),
    ):
        refused = violation(client.call("item_delete", request))
        assert refused["code"] == "has_edges", refused
        assert refused["details"]["edges"] == edges, refused
    assert (head(client), counts(client)) == before
    assert client.call("item_history", {"item_id": ada["item_id"]})["deleted"] is False
    assert client.call("text_read", {"path": "notes/owners.md"})["outcome"] == "served"

    for item in (edge, mention):
        gone = applied(client.call("item_delete", {"item_id": item["item_id"]}))
        assert gone["version"] == 2
    assert applied(client.call("item_delete", {"item_id": ada["item_id"]}))["version"] == 2
    assert applied(client.call("item_delete", {"path": "notes/owners.md"}))["version"] == 2
    assert counts(client) == {
        "text": 0,
        "media": 0,
        "person": 0,
        "component": 1,
        "owns": 0,
        "mentions": 0,
    }

    # A deleted node leaves a tombstone; its address is free for a new node.
    history = client.call("item_history", {"item_id": ada["item_id"]})
    assert (history["deleted"], [entry["change"] for entry in history["entries"]]) == (
        True,
        ["deleted", "created"],
    )
    reborn = applied(write(client, [person("ada", "Ada")]))["nodes"][0]
    assert reborn["version"] == 1 and reborn["item_id"] != ada["item_id"]


def test_deleting_by_identifier_has_the_refusals_of_any_deletion(client):
    """C20: an identifier that names nothing, a stale base and a text named
    by identifier are each refused by name."""
    source, first = ada_owns_billing(client)
    (edge,) = first["edges"]
    for request, code in (
        ({"item_id": "no-such-item"}, "not_found"),
        ({"item_id": edge["item_id"], "based_on": 7}, "version_conflict"),
        ({"item_id": source["item_id"]}, "invalid_request"),
    ):
        assert violation(client.call("item_delete", request))["code"] == code
    # A path and an identifier together delete the item at the path only when
    # it is the one the identifier names: here the path holds the text.
    both = violation(
        client.call("item_delete", {"item_id": edge["item_id"], "path": "notes/owners.md"})
    )
    assert (both["code"], both["details"]["item_id"]) == ("version_conflict", source["item_id"])
    is_error, payload = client.call_raw("item_delete", {})
    assert is_error and payload["code"] == "invalid_request", payload
    assert (
        applied(client.call("item_delete", {"item_id": edge["item_id"], "based_on": 1}))["version"]
        == 2
    )
    # Deleted once, it is no longer current.
    assert (
        violation(client.call("item_delete", {"item_id": edge["item_id"]}))["code"] == "not_found"
    )


def sources(client: Mcp, item: dict, **more) -> dict:
    return client.call("item_lineage", {"item_id": item["item_id"], "direction": "sources", **more})


def derived(client: Mcp, address: dict) -> dict:
    return client.call("item_lineage", {**address, "direction": "derived"})


def test_nodes_and_edges_have_lineage_in_both_directions(client):
    """C22: a node and an edge name what they were drawn from, the source
    lists them, and a rewritten source turns the citation stale."""
    source, first = ada_owns_billing(client)
    ada, billing = first["nodes"]
    (edge,) = first["edges"]

    for item in (ada, edge):
        page = sources(client, item)
        assert (page["outcome"], page["origin"], page["total"]) == ("served", "derived", 1), page
        (row,) = page["sources"]
        assert row == {
            "kind": "extraction",
            "processor": "agent-a",
            "item_id": source["item_id"],
            "version": 1,
            "state": "current",
            "source_kind": "text",
            "source_path": "notes/owners.md",
            "latest_version": 1,
        }
    plain = sources(client, billing)
    assert (plain["origin"], plain["sources"]) == ("original", [])

    listed = derived(client, {"path": "notes/owners.md"})
    assert listed["total"] == 2
    rows = {row["item_id"]: row for row in listed["derived"]}
    assert rows[ada["item_id"]] == {
        "item_id": ada["item_id"],
        "type": "person",
        "key": "ada",
        "version": 1,
        "kind": "extraction",
        "processor": "agent-a",
        "cites": [{"version": 1}],
        "cites_total": 1,
        "state": "current",
    }
    assert rows[edge["item_id"]]["type"] == "owns"
    assert "key" not in rows[edge["item_id"]] and "path" not in rows[edge["item_id"]]

    applied(
        client.call(
            "text_write", {"path": "notes/owners.md", "body": "Ada owns billing and search."}
        )
    )
    for item in (ada, edge):
        (row,) = sources(client, item)["sources"]
        assert (row["state"], row["latest_version"]) == ("stale", 2)
    assert {row["state"] for row in derived(client, {"path": "notes/owners.md"})["derived"]} == {
        "stale"
    }
    # Only citations of the version asked about.
    assert derived(client, {"item_id": source["item_id"], "version": 2})["derived"] == []
    assert derived(client, {"item_id": source["item_id"], "version": 1})["total"] == 2


def test_a_node_is_cited_like_a_text(client):
    """C22: a node can be a source. Its citers see it turn stale when it is
    written again and deleted when it is deleted, and it lists them."""
    _, first = ada_owns_billing(client)
    ada = first["nodes"][0]
    team = applied(
        write(client, [{"type": "component", "key": "search", "derived_from": cite(ada)}])
    )["nodes"][0]

    (row,) = sources(client, team)["sources"]
    assert (row["source_kind"], row["state"], "source_path" in row) == ("node", "current", False)
    (back,) = derived(client, {"item_id": ada["item_id"]})["derived"]
    assert (back["item_id"], back["type"], back["key"]) == (team["item_id"], "component", "search")

    applied(write(client, [person("ada", "Ada L.")]))
    (row,) = sources(client, team)["sources"]
    assert (row["state"], row["latest_version"]) == ("stale", 2)
    # The node's first version still says where it came from.
    assert sources(client, ada, version=1)["origin"] == "derived"
    assert sources(client, ada)["origin"] == "original"

    applied(client.call("item_delete", {"item_id": first["edges"][0]["item_id"]}))
    applied(client.call("item_delete", {"item_id": ada["item_id"]}))
    (row,) = sources(client, team)["sources"]
    assert (row["state"], row["latest_version"]) == ("source_deleted", 3)
    gone = sources(client, ada)
    assert gone == {
        "outcome": "deleted",
        "item_id": ada["item_id"],
        "version": 3,
        "position": head(client),
    }
    assert derived(client, {"item_id": ada["item_id"]})["total"] == 1

    # A citation of a node may not name a part of it: it is cited whole.
    refused = violation(
        write(
            client,
            [
                {
                    "type": "component",
                    "key": "x",
                    "derived_from": cite(team, range={"unit": "bytes", "start": 0, "end": 0}),
                }
            ],
        )
    )
    assert refused["code"] == "range_invalid"


def test_a_node_and_an_edge_have_a_version_list(client):
    """C22: every write and the deletion are versions, newest first, with
    who asked and where in the log; a node or an edge has no path."""
    _, first = ada_owns_billing(client)
    ada = first["nodes"][0]
    (edge,) = first["edges"]
    second = applied(write(client, [person("ada", "Ada L.")], edges=[owns("ada", "billing")]))
    third = applied(client.call("item_delete", {"item_id": edge["item_id"]}))

    history = client.call("item_history", {"item_id": ada["item_id"]})
    assert history["outcome"] == "served"
    assert (history["kind"], history["latest_version"], history["deleted"]) == ("node", 2, False)
    assert [
        (entry["version"], entry["change"], entry["position"]) for entry in history["entries"]
    ] == [
        (2, "written", second["position"]),
        (1, "created", first["position"]),
    ]
    assert all("path" not in entry for entry in history["entries"])
    assert {entry["initiated_by"] for entry in history["entries"]} == {"agent-a"}

    of_edge = client.call("item_history", {"item_id": edge["item_id"]})
    assert (of_edge["kind"], of_edge["latest_version"], of_edge["deleted"]) == ("edge", 3, True)
    assert [
        (entry["version"], entry["change"], entry["position"]) for entry in of_edge["entries"]
    ] == [
        (3, "deleted", third["position"]),
        (2, "written", second["position"]),
        (1, "created", first["position"]),
    ]
    page = client.call("item_history", {"item_id": edge["item_id"], "limit": 2})
    assert (page["partial"], page["next"], len(page["entries"])) == (True, 2, 2)
    rest = client.call(
        "item_history", {"item_id": edge["item_id"], "limit": 2, "cursor": page["next"]}
    )
    assert [entry["version"] for entry in rest["entries"]] == [1]
    assert rest["partial"] is False

    # A text's entries still carry the path it had.
    text = client.call("item_history", {"path": "notes/owners.md"})
    assert [entry["path"] for entry in text["entries"]] == ["notes/owners.md"]


def test_structure_and_its_lineage_survive_a_restart(tmp_path):
    """C18, C22: nodes, edges, their counts, version lists and citations
    are folded from the log; a restarted daemon answers the same."""
    build_binary()
    first = Daemon(tmp_path)
    try:
        client = Mcp(first.address)
        source, receipt = ada_owns_billing(client)
        applied(write(client, [person("ada", "Ada L.", derived_from=cite(source))]))
        ada = receipt["nodes"][0]
        (edge,) = receipt["edges"]
        reads = [
            ("type_list", {}),
            ("item_history", {"item_id": ada["item_id"]}),
            ("item_history", {"item_id": edge["item_id"]}),
            ("item_lineage", {"item_id": ada["item_id"], "direction": "sources"}),
            ("item_lineage", {"item_id": ada["item_id"], "version": 1, "direction": "sources"}),
            ("item_lineage", {"item_id": edge["item_id"], "direction": "sources"}),
            ("item_lineage", {"path": "notes/owners.md", "direction": "derived"}),
        ]
        before = [client.call(tool, arguments) for tool, arguments in reads]
    finally:
        first.stop()
    second = Daemon(tmp_path)
    try:
        client = Mcp(second.address)
        assert [client.call(tool, arguments) for tool, arguments in reads] == before
        # The address still leads to the same node, and an edge still holds it.
        again = applied(write(client, [person("ada", "Ada")]))
        assert again["nodes"] == [{"item_id": ada["item_id"], "version": 3}]
        assert (
            violation(client.call("item_delete", {"item_id": ada["item_id"]}))["code"]
            == "has_edges"
        )
    finally:
        second.stop()


def test_structure_is_per_tenant_and_writing_it_needs_the_write_verb(daemon):
    """C18: another tenant sees none of it; a reader may not write it."""
    owner = Mcp(daemon.address, token="token-a")
    _, receipt = ada_owns_billing(owner)
    ada = receipt["nodes"][0]
    other = Mcp(daemon.address, token="token-b")
    assert other.call("item_history", {"item_id": ada["item_id"]})["outcome"] == "not_found"
    assert (
        other.call("item_lineage", {"item_id": ada["item_id"], "direction": "sources"})["outcome"]
        == "not_found"
    )

    reader = Mcp(daemon.address, token="token-a-read")
    assert reader.call("item_history", {"item_id": ada["item_id"]})["outcome"] == "served"
    is_error, payload = reader.call_raw("graph_write", {"nodes": [person("bob", "Bob")]})
    assert is_error and payload["code"] == "no_grant", payload


def test_a_call_with_no_element_or_too_many_is_refused_before_anything_is_judged(client):
    """C18: a write carries at least one element and at most two hundred."""
    seeded(client)
    before = head(client)
    is_error, payload = client.call_raw("graph_write", {"nodes": [], "edges": []})
    assert is_error and payload["code"] == "invalid_request", payload
    crowd = [{"type": "component", "key": f"c{index}"} for index in range(201)]
    is_error, payload = client.call_raw("graph_write", {"nodes": crowd})
    assert is_error and payload["code"] == "limit_too_large", payload
    assert (head(client), counts(client)["component"]) == (before, 0)

    receipt = applied(write(client, crowd[:200]))
    assert len(receipt["nodes"]) == 200
    assert (head(client), counts(client)["component"]) == (before + 1, 200)


# --- C21: reading structure -------------------------------------------------------

KNOWS = {"kind": "edge", "name": "knows", "from": ["person"], "to": ["person", "text"]}


def knows(first: str, second: str) -> dict:
    return {
        "type": "knows",
        "from": {"type": "person", "key": first},
        "to": {"type": "person", "key": second},
    }


def ring(client: Mcp) -> tuple[dict, dict]:
    """Ada owns billing, drawn from a note; ada knows bob knows cy knows
    ada, and cy knows the note. Returns the note's receipt and a map from
    a short name to the item_id it was given."""
    source = note(client)
    seeded(client)
    applied(define(client, KNOWS))
    receipt = applied(
        write(
            client,
            [
                person("ada", "Ada", derived_from=cite(source)),
                person("bob", "Bob"),
                person("cy", "Cy"),
                {"type": "component", "key": "billing"},
            ],
            [
                owns("ada", "billing", derived_from=cite(source)),
                knows("ada", "bob"),
                knows("bob", "cy"),
                knows("cy", "ada"),
                {
                    "type": "knows",
                    "from": {"type": "person", "key": "cy"},
                    "to": {"id": source["item_id"]},
                },
            ],
        )
    )
    names = ["ada", "bob", "cy", "billing", "owns", "ada-bob", "bob-cy", "cy-ada", "cy-note"]
    ids = {
        name: entry["item_id"]
        for name, entry in zip(names, receipt["nodes"] + receipt["edges"], strict=True)
    }
    ids["note"] = source["item_id"]
    return receipt, ids


def walk(client: Mcp, start: dict, **more) -> dict:
    result = client.call("graph_walk", {"from": start, **more})
    assert result["outcome"] == "served", result
    return result


def test_a_node_and_an_edge_read_back_by_key_identifier_and_version(client):
    """C21: node_read by type and key, by identifier, and at an earlier
    version; the item carries its fields and what it was drawn from."""
    receipt, ids = ring(client)
    ada = client.call("node_read", {"node": {"type": "person", "key": "ada"}})
    assert ada == {
        "outcome": "served",
        "item": {
            "item_id": ids["ada"],
            "kind": "node",
            "type": "person",
            "key": "ada",
            "version": 1,
            "schema_version": 4,
            "fields": display("Ada"),
        },
        "sources_total": 1,
        "sources": [
            {
                "kind": "extraction",
                "processor": "agent-a",
                "item_id": ids["note"],
                "version": 1,
                "state": "current",
                "source_kind": "text",
                "source_path": "notes/owners.md",
                "latest_version": 1,
            }
        ],
        "position": receipt["position"],
    }
    by_id = client.call("node_read", {"node": {"id": ids["ada"]}})
    assert by_id == {**ada, "latest_version": 1, "deleted": False}

    edge = client.call("node_read", {"node": {"id": ids["owns"]}})
    assert edge["item"] == {
        "item_id": ids["owns"],
        "kind": "edge",
        "type": "owns",
        "from": ids["ada"],
        "to": ids["billing"],
        "version": 1,
        "schema_version": 4,
        "fields": SINCE,
    }
    assert edge["sources_total"] == 1

    # Written again: the first version still reads, and says where the node is now.
    applied(write(client, [person("ada", "Ada L.")]))
    first = client.call("node_read", {"node": {"id": ids["ada"]}, "version": 1})
    assert (first["item"]["fields"], first["sources_total"]) == (display("Ada"), 1)
    assert (first["latest_version"], first["deleted"]) == (2, False)
    now = client.call("node_read", {"node": {"type": "person", "key": "ada"}})
    assert (now["item"]["version"], now["item"]["fields"], now["sources_total"]) == (
        2,
        display("Ada L."),
        0,
    )


def test_a_node_read_names_what_it_cannot_find(client):
    """C21: an undeclared type is refused with the declared node types;
    nothing at the address is not found; a deleted item says so."""
    _, ids = ring(client)
    for missing in ("persn", "owns", "text"):
        is_error, payload = client.call_raw("node_read", {"node": {"type": missing, "key": "ada"}})
        assert is_error and payload["code"] == "type_not_found", payload
        assert "component, person" in payload["message"]
    for absent in ({"type": "person", "key": "zed"}, {"id": "no-such-item"}, {"id": ids["note"]}):
        assert client.call("node_read", {"node": absent}) == {
            "outcome": "not_found",
            "node": absent,
        }
    is_error, payload = client.call_raw(
        "node_read", {"node": {"type": "person", "key": "ada"}, "version": 1}
    )
    assert is_error and payload["code"] == "invalid_request", payload
    assert client.call("node_read", {"node": {"id": ids["ada"]}, "version": 9}) == {
        "outcome": "not_found",
        "node": {"id": ids["ada"]},
    }

    gone = applied(client.call("item_delete", {"item_id": ids["owns"]}))
    assert client.call("node_read", {"node": {"id": ids["owns"]}}) == {
        "outcome": "deleted",
        "item_id": ids["owns"],
        "kind": "edge",
        "version": 2,
        "position": gone["position"],
    }
    before = client.call("node_read", {"node": {"id": ids["owns"]}, "version": 1})
    assert (before["outcome"], before["deleted"], before["latest_version"]) == ("served", True, 2)


def test_a_listing_pages_through_the_nodes_of_a_type(client):
    """C21: node_list gives every current node of the type once, in key
    order, a page at a time, with the type's total; a prefix narrows it."""
    seeded(client)
    keys = ["ada", "al", "alba", "bob", "cy", "dee", "eve"]
    applied(write(client, [person(key, key.title()) for key in reversed(keys)]))
    applied(write(client, [{"type": "component", "key": "ada-service"}]))

    seen: list[str] = []
    cursor = None
    pages = 0
    while True:
        request = {"type": "person", "limit": 3} | ({"cursor": cursor} if cursor else {})
        listed = client.call("node_list", request)
        assert (listed["outcome"], listed["total"]) == ("served", 7), listed
        assert len(listed["nodes"]) <= 3
        seen += [row["key"] for row in listed["nodes"]]
        pages += 1
        assert pages <= len(keys), "the pages do not come to an end"
        assert ("next" in listed) == listed["partial"]
        if not listed["partial"]:
            break
        cursor = listed["next"]
        assert cursor == seen[-1]
    assert (seen, pages) == (keys, 3)
    row = client.call("node_list", {"type": "person", "limit": 1})["nodes"][0]
    assert set(row) == {"item_id", "key", "version"} and row["version"] == 1

    narrowed = client.call("node_list", {"type": "person", "key_prefix": "al"})
    assert ([row["key"] for row in narrowed["nodes"]], narrowed["total"], narrowed["partial"]) == (
        ["al", "alba"],
        7,
        False,
    )
    # A declared type with no nodes is an empty page; what is no node type is refused.
    applied(define(client, {"kind": "node", "name": "team"}))
    empty = client.call("node_list", {"type": "team"})
    assert (empty["nodes"], empty["total"], empty["partial"]) == ([], 0, False)
    for missing in ("persn", "owns", "text"):
        is_error, payload = client.call_raw("node_list", {"type": missing})
        assert is_error and payload["code"] == "type_not_found", payload
        assert "component, person, team" in payload["message"]
    is_error, payload = client.call_raw("node_list", {"type": "person", "limit": 201})
    assert is_error and payload["code"] == "limit_too_large", payload


def followed(result: dict) -> list[tuple[str, int]]:
    return [(edge["item_id"], edge["depth"]) for edge in result["edges"]]


def reached(result: dict) -> list[tuple[str, int]]:
    return [(item["item_id"], item["depth"]) for item in result["items"]]


def test_a_walk_follows_edges_by_depth_direction_and_type(client):
    """C21: graph_walk takes the steps asked for, the way asked for, along
    the edge types asked for; each edge and item says its step."""
    _, ids = ring(client)
    ada = {"type": "person", "key": "ada"}

    one = walk(client, ada)
    assert one["start"] == ids["ada"]
    assert followed(one) == [(ids["owns"], 1), (ids["ada-bob"], 1)]
    assert one["items"] == [
        {
            "item_id": ids["billing"],
            "type": "component",
            "key": "billing",
            "version": 1,
            "depth": 1,
        },
        {"item_id": ids["bob"], "type": "person", "key": "bob", "version": 1, "depth": 1},
    ]
    assert one["edges"][0] == {
        "item_id": ids["owns"],
        "type": "owns",
        "from": ids["ada"],
        "to": ids["billing"],
        "depth": 1,
    }
    assert (one["partial"], "stopped_at" in one) == (False, False)
    assert walk(client, {"id": ids["ada"]})["edges"] == one["edges"]

    assert followed(walk(client, ada, edge_types=["owns"])) == [(ids["owns"], 1)]
    assert followed(walk(client, ada, direction="in")) == [(ids["cy-ada"], 1)]
    assert followed(walk(client, ada, direction="both")) == [
        (ids["owns"], 1),
        (ids["ada-bob"], 1),
        (ids["cy-ada"], 1),
    ]
    two = walk(client, ada, edge_types=["knows"], depth=2)
    assert followed(two) == [(ids["ada-bob"], 1), (ids["bob-cy"], 2)]
    assert reached(two) == [(ids["bob"], 1), (ids["cy"], 2)]

    # A text is a place to start, and is reached by its path.
    back = walk(client, {"id": ids["note"]}, direction="in")
    assert (followed(back), reached(back)) == ([(ids["cy-note"], 1)], [(ids["cy"], 1)])


def test_a_walk_stops_on_a_ring_and_at_its_edge_bound(client):
    """C21: ada knows bob knows cy knows ada. Three steps follow each edge
    once and reach each item once; a bound on edges stops the walk in the
    step where it is met and says which step that was."""
    _, ids = ring(client)
    ada = {"type": "person", "key": "ada"}
    around = walk(client, ada, edge_types=["knows"], depth=3)
    assert sorted(followed(around)) == sorted(
        [(ids["ada-bob"], 1), (ids["bob-cy"], 2), (ids["cy-ada"], 3), (ids["cy-note"], 3)]
    )
    assert reached(around) == [(ids["bob"], 1), (ids["cy"], 2), (ids["note"], 3)]
    assert around["items"][2] == {
        "item_id": ids["note"],
        "type": "text",
        "path": "notes/owners.md",
        "version": 1,
        "depth": 3,
    }
    assert around["partial"] is False

    every_way = walk(client, {"type": "person", "key": "bob"}, direction="both", depth=3)
    assert len(every_way["edges"]) == len({edge["item_id"] for edge in every_way["edges"]}) == 5
    assert ids["bob"] not in {item["item_id"] for item in every_way["items"]}

    cut = walk(client, ada, direction="both", depth=3, limit=4)
    assert (cut["partial"], cut["stopped_at"], len(cut["edges"])) == (True, 2, 4)
    assert [edge["depth"] for edge in cut["edges"]] == [1, 1, 1, 2], "the first step is whole"
    assert walk(client, ada, direction="both", depth=3, limit=5)["partial"] is False


def test_a_walk_names_what_it_cannot_start_from_or_follow(client):
    """C21: an undeclared edge type and a bound out of range are refused by
    name; nothing current to start from is not found."""
    _, ids = ring(client)
    ada = {"type": "person", "key": "ada"}
    for missing in ("knws", "person"):
        is_error, payload = client.call_raw("graph_walk", {"from": ada, "edge_types": [missing]})
        assert is_error and payload["code"] == "type_not_found", payload
        assert "knows, owns" in payload["message"]
    for bounds in ({"depth": 4}, {"limit": 201}):
        is_error, payload = client.call_raw("graph_walk", {"from": ada, **bounds})
        assert is_error and payload["code"] == "limit_too_large", payload
    for absent in ({"type": "person", "key": "zed"}, {"id": "no-such-item"}, {"id": ids["owns"]}):
        assert client.call("graph_walk", {"from": absent}) == {
            "outcome": "not_found",
            "from": absent,
        }


def test_every_structural_read_sees_what_a_receipt_position_names(client):
    """C21: with the position of the write's receipt, each of the four reads
    has the structure; asked for a later position, each says it is not
    caught up rather than answering from what it has."""
    receipt, _ = ring(client)
    ada = {"type": "person", "key": "ada"}
    reads = [
        ("node_read", {"node": ada}),
        ("node_list", {"type": "person"}),
        ("graph_walk", {"from": ada}),
        ("type_list", {}),
    ]
    for tool, arguments in reads:
        seen = client.call(tool, {**arguments, "at_least": receipt["position"]})
        assert (seen["outcome"], seen["position"]) == ("served", receipt["position"]), (tool, seen)
        ahead = client.call(tool, {**arguments, "at_least": receipt["position"] + 3})
        assert ahead == {
            "outcome": "not_caught_up",
            "watermark": receipt["position"],
            "requested": receipt["position"] + 3,
        }, tool


def test_structural_reads_survive_a_restart_and_stay_in_their_tenant(tmp_path):
    """C21: the reads answer from folded state: a restarted daemon gives
    the same answers, and another tenant sees none of it."""
    build_binary()
    first = Daemon(tmp_path)
    try:
        client = Mcp(first.address)
        _, ids = ring(client)
        ada = {"type": "person", "key": "ada"}
        reads = [
            ("node_read", {"node": ada}),
            ("node_read", {"node": {"id": ids["owns"]}}),
            ("node_list", {"type": "person"}),
            ("graph_walk", {"from": ada, "direction": "both", "depth": 3}),
        ]
        before = [client.call(tool, arguments) for tool, arguments in reads]
    finally:
        first.stop()
    second = Daemon(tmp_path)
    try:
        assert [Mcp(second.address).call(tool, arguments) for tool, arguments in reads] == before
        other = Mcp(second.address, token="token-b")
        assert other.call("node_read", {"node": {"id": ids["ada"]}})["outcome"] == "not_found"
        assert other.call("graph_walk", {"from": {"id": ids["ada"]}})["outcome"] == "not_found"
        is_error, payload = other.call_raw("node_list", {"type": "person"})
        assert is_error and payload["code"] == "type_not_found", payload
        reader = Mcp(second.address, token="token-a-read")
        assert reader.call("node_read", {"node": ada})["outcome"] == "served"
    finally:
        second.stop()


def test_describe_lists_the_four_structural_access_paths(client):
    """C21: the four reads of structure are baseline access paths: ready,
    and served by the backend that holds current state."""
    paths = {path["name"]: path for path in client.call("describe", {})["access_paths"]}
    structural = ["by_key", "by_type", "adjacency", "types"]
    assert [name for name in paths if name in structural] == structural
    for name in ("by_key", "by_type", "adjacency", "types"):
        assert paths[name]["status"] == "ready"
        assert paths[name]["provider"] == paths["by_path"]["provider"]
    assert {"node_read", "node_list", "graph_walk"} <= {tool["name"] for tool in client.tools()}


def test_describe_reports_the_limits_structure_is_held_to(client):
    """C21: the limits describe reports are the ones in force: one over
    each is refused by name, and exactly each is served."""
    seeded(client)
    limits = client.call("describe", {})["limits"]
    of_structure = ("graph_elements", "node_key_bytes", "type_fields", "walk_depth", "walk_edges")
    assert {name: limits[name] for name in of_structure} == {
        "graph_elements": 200,
        "node_key_bytes": 256,
        "type_fields": 64,
        "walk_depth": 3,
        "walk_edges": 200,
    }
    crowd = [
        {"type": "component", "key": f"c{index}"} for index in range(limits["graph_elements"] + 1)
    ]
    assert client.call_raw("graph_write", {"nodes": crowd})[1]["code"] == "limit_too_large"
    assert applied(write(client, crowd[1:]))["nodes"][0]["version"] == 1

    long_key = "k" * limits["node_key_bytes"]
    assert applied(write(client, [{"type": "component", "key": long_key}]))["nodes"]
    assert client.call_raw(
        "graph_write", {"nodes": [{"type": "component", "key": long_key + "k"}]}
    )[0]

    fields = [{"name": f"f{index}", "value": "text"} for index in range(limits["type_fields"] + 1)]
    wide = define(client, {"kind": "node", "name": "wide", "fields": fields})
    assert wide["outcome"] == "rejected", wide
    applied(define(client, {"kind": "node", "name": "wide", "fields": fields[1:]}))

    start = {"type": "component", "key": "c1"}
    at_the_limits = {"from": start, "depth": limits["walk_depth"], "limit": limits["walk_edges"]}
    assert client.call("graph_walk", at_the_limits)["outcome"] == "served"
    for over in ({"depth": limits["walk_depth"] + 1}, {"limit": limits["walk_edges"] + 1}):
        is_error, payload = client.call_raw("graph_walk", {"from": start, **over})
        assert is_error and payload["code"] == "limit_too_large", payload
