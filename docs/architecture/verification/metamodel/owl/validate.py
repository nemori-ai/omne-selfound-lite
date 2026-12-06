"""Prove the engram SHACL shapes accept and reject what they should, and check the OWL categories.

Run from any directory:
    uv run --no-project --python 3.12 --with pyshacl --with rdflib --with owlrl python validate.py
"""

from __future__ import annotations

import importlib.util
import sys
import traceback
from collections.abc import Callable
from pathlib import Path

import owlrl
import pyshacl
import rdflib
from rdflib import RDF, Graph, Namespace, URIRef

HERE = Path(__file__).resolve().parent
FORMAL = HERE.parent
EXAMPLES = HERE / "examples"
SHAPES_MAIN = FORMAL / "shacl" / "engram-shapes.ttl"
SHAPES_S7A = FORMAL / "shacl" / "engram-shapes-s7a.ttl"
GENERATOR = FORMAL / "shacl" / "gen_topology_shapes.py"

ENG = Namespace("https://example.org/omne/engram#")
EX = Namespace("https://example.org/omne/example#")
SH = Namespace("http://www.w3.org/ns/shacl#")
PROV = Namespace("http://www.w3.org/ns/prov#")
DAML_ERROR_MESSAGE = URIRef("http://www.daml.org/2002/03/agents/agent-ont#ErrorMessage")
FOREST_SHAPE_IRI = "https://example.org/omne/topology#forest-childOf"

Finding = tuple[str, str, str]

results: list[tuple[str, bool, str]] = []


def load(path: Path) -> Graph:
    return Graph().parse(path, format="turtle")


def local(term: object) -> str:
    text = str(term)
    return text.rsplit("#", 1)[-1] if "#" in text else text


def record(name: str, ok: bool, detail: str = "") -> None:
    results.append((name, ok, detail))
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail and not ok else ""))


def check(name: str) -> Callable[[Callable[[], str | None]], Callable[[], str | None]]:
    def wrap(fn: Callable[[], str | None]) -> Callable[[], str | None]:
        try:
            problem = fn()
        except Exception as error:
            record(name, False, f"{type(error).__name__}: {error}")
            traceback.print_exc()
        else:
            record(name, problem is None, problem or "")
        return fn

    return wrap


spec = importlib.util.spec_from_file_location("gen_topology_shapes", GENERATOR)
assert spec and spec.loader
gen = importlib.util.module_from_spec(spec)
sys.modules["gen_topology_shapes"] = gen
spec.loader.exec_module(gen)

ONTOLOGY = load(HERE / "engram-meta.ttl")
BUILTIN = load(HERE / "builtin.ttl")
MAIN = load(SHAPES_MAIN)
S7A = load(SHAPES_S7A)
FOREST = Graph().parse(
    data=gen.generate(str(EX.childOf), gen.NAMED_SHAPES["forest"], FOREST_SHAPE_IRI, str(EX.Person)),
    format="turtle",
)


def validate(data: Graph, shapes: Graph) -> tuple[bool, set[Finding]]:
    conforms, report, _ = pyshacl.validate(
        data + BUILTIN,
        shacl_graph=shapes,
        ont_graph=ONTOLOGY,
        inference="none",
        abort_on_first=False,
    )
    found: set[Finding] = set()
    for result in report.subjects(RDF.type, SH.ValidationResult):
        source = report.value(result, SH.sourceShape)
        owner = shapes.value(None, SH.property, source) or source
        found.add(
            (
                local(owner),
                local(report.value(result, SH.sourceConstraintComponent)),
                local(report.value(result, SH.focusNode)),
            )
        )
    return conforms, found


def conforms_check(name: str, data_file: str, shapes: Graph) -> None:
    @check(name)
    def _() -> str | None:
        ok, found = validate(load(EXAMPLES / data_file), shapes)
        return None if ok else f"unexpected findings {sorted(found)}"


def rejected_check(name: str, data_file: str, shapes: Graph, expected: set[Finding]) -> None:
    @check(name)
    def _() -> str | None:
        ok, found = validate(load(EXAMPLES / data_file), shapes)
        if ok:
            return "data conformed"
        return None if found == expected else f"expected {sorted(expected)}, got {sorted(found)}"


def closure(*graphs: Graph) -> Graph:
    merged = Graph()
    for graph in graphs:
        merged += graph
    owlrl.DeductiveClosure(owlrl.OWLRL_Semantics, axiomatic_triples=False, datatype_axioms=False).expand(merged)
    return merged


def inconsistencies(graph: Graph) -> list[str]:
    return [
        str(graph.value(node, URIRef("http://www.daml.org/2002/03/agents/agent-ont#error")))
        for node in graph.subjects(RDF.type, DAML_ERROR_MESSAGE)
    ]


conforms_check("valid.ttl conforms to the main shapes", "valid.ttl", MAIN)
conforms_check("valid.ttl conforms to the generated forest shape", "valid.ttl", FOREST)

COVERED = {
    "S1": ENG.Node,
    "S2": ENG.Edge,
    "S3": ENG.Mutation,
    "S4": ENG.Schema,
    "S5": ENG.Field,
    "S6": ENG.Representation,
    "S7": ENG.Derived,
    "S8": ENG.Domain,
    "S10": ENG.MediaItem,
    "S11": ENG.Extraction,
}
for shape, cls in COVERED.items():

    @check(f"valid.ttl holds a focus node for {shape}")
    def _(cls: URIRef = cls) -> str | None:
        merged = load(EXAMPLES / "valid.ttl") + ONTOLOGY
        hit = merged.query("ASK { ?x a/<http://www.w3.org/2000/01/rdf-schema#subClassOf>* ?c }", initBindings={"c": cls})
        return None if hit.askAnswer else f"no instance of {local(cls)}"

rejected_check(
    "invalid-S1-node-two-types.ttl is rejected by S1",
    "invalid-S1-node-two-types.ttl",
    MAIN,
    {("S1", "MaxCountConstraintComponent", "n1")},
)
rejected_check(
    "invalid-S2-cross-tenant-edge.ttl is rejected by S2",
    "invalid-S2-cross-tenant-edge.ttl",
    MAIN,
    {("S2", "SPARQLConstraintComponent", "e1")},
)
rejected_check(
    "invalid-S3-mutation-no-initiator.ttl is rejected by S3",
    "invalid-S3-mutation-no-initiator.ttl",
    MAIN,
    {("S3", "MinCountConstraintComponent", "m1")},
)
rejected_check(
    "invalid-S3-bad-kind.ttl is rejected by S3",
    "invalid-S3-bad-kind.ttl",
    MAIN,
    {("S3", "PatternConstraintComponent", "m1")},
)
rejected_check(
    "invalid-S4-duplicate-field-id.ttl is rejected by S4",
    "invalid-S4-duplicate-field-id.ttl",
    MAIN,
    {("S4", "SPARQLConstraintComponent", "schema1")},
)
rejected_check(
    "invalid-S6-representation-with-tenant.ttl is rejected by S6",
    "invalid-S6-representation-with-tenant.ttl",
    MAIN,
    {("S6", "SPARQLConstraintComponent", "vp1")},
)
rejected_check(
    "invalid-S7-ungrounded-cycle.ttl is rejected by S7",
    "invalid-S7-ungrounded-cycle.ttl",
    MAIN,
    {("S7", "SPARQLConstraintComponent", "der1"), ("S7", "SPARQLConstraintComponent", "der2")},
)
rejected_check(
    "invalid-S7-retracted-evidence.ttl is rejected by S7",
    "invalid-S7-retracted-evidence.ttl",
    MAIN,
    {("S7", "SPARQLConstraintComponent", "der1"), ("S7", "SPARQLConstraintComponent", "der2")},
)
conforms_check("depth2-grounded.ttl conforms to the main shapes (S7)", "depth2-grounded.ttl", MAIN)
rejected_check(
    "depth2-grounded.ttl is rejected by S7a",
    "depth2-grounded.ttl",
    S7A,
    {("S7a", "SPARQLConstraintComponent", "der2")},
)
rejected_check(
    "invalid-T-forest-two-parents.ttl is rejected by the forest shape (functional)",
    "invalid-T-forest-two-parents.ttl",
    FOREST,
    {("forest-childOf", "MaxCountConstraintComponent", "p3")},
)
rejected_check(
    "invalid-T-forest-cycle.ttl is rejected by the forest shape (acyclic)",
    "invalid-T-forest-cycle.ttl",
    FOREST,
    {
        ("forest-childOf", "SPARQLConstraintComponent", "p1"),
        ("forest-childOf", "SPARQLConstraintComponent", "p2"),
    },
)
rejected_check(
    "invalid-S8-two-active-covenants.ttl is rejected by S8",
    "invalid-S8-two-active-covenants.ttl",
    MAIN,
    {("S8", "MaxCountConstraintComponent", "d1")},
)
conforms_check("valid-media.ttl conforms to the main shapes (S10 and S11)", "valid-media.ttl", MAIN)
conforms_check(
    "valid-media-only.ttl conforms: an empty declaration admits media items",
    "valid-media-only.ttl",
    MAIN,
)


@check("valid-media-only.ttl declares no node type")
def _() -> str | None:
    graph = load(EXAMPLES / "valid-media-only.ttl")
    return None if not list(graph.subjects(ENG.hasNodeType, None)) else "declares a node type"
rejected_check(
    "invalid-S10-duplicate-path.ttl is rejected by S10",
    "invalid-S10-duplicate-path.ttl",
    MAIN,
    {("S10", "SPARQLConstraintComponent", "media1")},
)
rejected_check(
    "invalid-S11-no-source-version.ttl is rejected by S11",
    "invalid-S11-no-source-version.ttl",
    MAIN,
    {("S11", "MinCountConstraintComponent", "ext1")},
)


def meta_valid(shapes: Graph) -> str | None:
    pyshacl.validate(Graph(), shacl_graph=shapes, meta_shacl=True, inference="none")
    return None


@check("meta-SHACL accepts engram-shapes.ttl")
def _() -> str | None:
    return meta_valid(MAIN)


@check("meta-SHACL accepts engram-shapes-s7a.ttl")
def _() -> str | None:
    return meta_valid(S7A)


@check("meta-SHACL accepts the generated forest shape")
def _() -> str | None:
    return meta_valid(FOREST)


@check("meta-SHACL accepts the generated chain and dag shapes")
def _() -> str | None:
    for name in ("chain", "dag"):
        text = gen.generate(str(EX.childOf), gen.NAMED_SHAPES[name], f"https://example.org/omne/topology#{name}", str(EX.Person))
        meta_valid(Graph().parse(data=text, format="turtle"))
    return None


@check("meta-SHACL rejects a malformed shapes graph")
def _() -> str | None:
    broken = Graph().parse(
        data='@prefix sh: <http://www.w3.org/ns/shacl#> . <urn:x> a sh:NodeShape ; sh:property [ sh:path <urn:p> ; sh:minCount "x" ] .',
        format="turtle",
    )
    try:
        meta_valid(broken)
    except Exception:
        return None
    return "malformed shapes graph was accepted"


META_SCHEMA = load(EXAMPLES / "meta-schema.ttl")


@check("meta-schema.ttl conforms to the main shapes (S4 and S5 included)")
def _() -> str | None:
    ok, found = validate(META_SCHEMA, MAIN)
    return None if ok else f"findings {sorted(found)}"


@check("meta-schema.ttl describes the four types and three relations")
def _() -> str | None:
    label = URIRef("http://www.w3.org/2000/01/rdf-schema#label")
    node_types = {str(META_SCHEMA.value(t, label)) for t in META_SCHEMA.subjects(RDF.type, ENG.NodeType)}
    edge_types = {str(META_SCHEMA.value(t, label)) for t in META_SCHEMA.subjects(RDF.type, ENG.EdgeType)}
    fields = list(META_SCHEMA.subjects(RDF.type, ENG.Field))
    wanted_nodes = {"Schema", "NodeType", "EdgeType", "Field"}
    wanted_edges = {"hasNodeType", "hasEdgeType", "hasField"}
    if node_types != wanted_nodes or edge_types != wanted_edges or len(fields) < 4:
        return f"node types {sorted(node_types)}, edge types {sorted(edge_types)}, fields {len(fields)}"
    return None


@check("S4 and S5 have targets in meta-schema.ttl: a duplicated field id is caught")
def _() -> str | None:
    mutated = Graph()
    mutated += META_SCHEMA
    first, second = sorted(META_SCHEMA.subjects(RDF.type, ENG.Field))[:2]
    mutated.set((second, ENG.fieldId, META_SCHEMA.value(first, ENG.fieldId)))
    ok, found = validate(mutated, MAIN)
    expected = {("S4", "SPARQLConstraintComponent", "EngramMeta")}
    return None if not ok and found == expected else f"got {sorted(found)}"


@check("S5 has targets in meta-schema.ttl: a second tombstone flag is caught")
def _() -> str | None:
    mutated = Graph()
    mutated += META_SCHEMA
    field = sorted(META_SCHEMA.subjects(RDF.type, ENG.Field))[0]
    mutated.add((field, ENG.tombstoned, rdflib.Literal(True)))
    mutated.add((field, ENG.tombstoned, rdflib.Literal(False)))
    ok, found = validate(mutated, MAIN)
    owners = {owner for owner, _, _ in found}
    return None if not ok and owners == {"S5"} else f"got {sorted(found)}"


@check("OWL-RL closure finds the Node and Mutation overlap inconsistent")
def _() -> str | None:
    errors = inconsistencies(closure(ONTOLOGY, load(EXAMPLES / "invalid-disjoint-node-mutation.ttl")))
    named = [e for e in errors if "Disjoint classes" in e and "#both" in e]
    return None if named else f"error triples: {errors}"


conforms_check(
    "valid-text-only.ttl conforms: an empty declaration admits text items",
    "valid-text-only.ttl",
    MAIN,
)


@check("valid-text-only.ttl declares no type and holds a focus node for S9")
def _() -> str | None:
    data = load(EXAMPLES / "valid-text-only.ttl")
    declared = list(data.subject_objects(ENG.hasNodeType)) + list(data.subject_objects(ENG.hasEdgeType))
    items = set(data.subjects(RDF.type, ENG.TextItem))
    return None if not declared and len(items) == 3 else f"declared {declared}, items {len(items)}"


rejected_check(
    "invalid-S9-duplicate-path.ttl is rejected by S9",
    "invalid-S9-duplicate-path.ttl",
    MAIN,
    {("S9", "SPARQLConstraintComponent", "x1"), ("S9", "SPARQLConstraintComponent", "x2")},
)
rejected_check(
    "invalid-S9-retyped-text.ttl is rejected by S9",
    "invalid-S9-retyped-text.ttl",
    MAIN,
    {("S9", "HasValueConstraintComponent", "x1")},
)


@check("OWL-RL closure of valid-text-only.ttl is consistent")
def _() -> str | None:
    errors = inconsistencies(closure(ONTOLOGY, load(EXAMPLES / "valid-text-only.ttl")))
    return None if not errors else f"error triples: {errors}"


@check("OWL-RL closure of valid.ttl is consistent")
def _() -> str | None:
    errors = inconsistencies(closure(ONTOLOGY, load(EXAMPLES / "valid.ttl")))
    return None if not errors else f"error triples: {errors}"


CLOSED_VALID = closure(ONTOLOGY, load(EXAMPLES / "valid.ttl"))


@check("closure types every eng:Mutation in valid.ttl as prov:Activity")
def _() -> str | None:
    mutations = set(load(EXAMPLES / "valid.ttl").subjects(RDF.type, ENG.Mutation))
    missing = [m for m in mutations if (m, RDF.type, PROV.Activity) not in CLOSED_VALID]
    return None if mutations and not missing else f"mutations {len(mutations)}, missing {missing}"


@check("closure gives every eng:initiatedBy a prov:wasAssociatedWith")
def _() -> str | None:
    pairs = list(load(EXAMPLES / "valid.ttl").subject_objects(ENG.initiatedBy))
    missing = [(m, a) for m, a in pairs if (m, PROV.wasAssociatedWith, a) not in CLOSED_VALID]
    return None if pairs and not missing else f"pairs {len(pairs)}, missing {missing}"


failed = [name for name, ok, _ in results if not ok]
print(f"\nversions: pyshacl {pyshacl.__version__}, rdflib {rdflib.__version__}, owlrl {owlrl.__version__}")
print(f"{len(results) - len(failed)} of {len(results)} checks passed")
for name in failed:
    print(f"FAILED: {name}")
raise SystemExit(1 if failed else 0)
