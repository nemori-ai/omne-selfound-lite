"""Generate SHACL topology shapes from an edge property and a set of atomic properties.

Of the five atoms only ``acyclic`` needs SHACL-SPARQL; the other four are SHACL Core.
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from typing import Final, Literal

AtomKind = Literal["functional", "inverse_functional", "acyclic", "out_degree", "in_degree"]

_IRI: Final = re.compile(r"^[^\s<>\"{}|\\^`]+$")


@dataclass(frozen=True)
class Atom:
    """One atomic topology property; ``lo`` and ``hi`` apply to the degree atoms only."""

    kind: AtomKind
    lo: int = 0
    hi: int | None = None


FUNCTIONAL: Final = Atom("functional")
INVERSE_FUNCTIONAL: Final = Atom("inverse_functional")
ACYCLIC: Final = Atom("acyclic")


def out_degree(lo: int, hi: int | None) -> Atom:
    return Atom("out_degree", lo, hi)


def in_degree(lo: int, hi: int | None) -> Atom:
    return Atom("in_degree", lo, hi)


NAMED_SHAPES: Final[dict[str, tuple[Atom, ...]]] = {
    "forest": (FUNCTIONAL, ACYCLIC),
    "chain": (FUNCTIONAL, INVERSE_FUNCTIONAL, ACYCLIC),
    "dag": (ACYCLIC,),
}

_SUFFIX: Final[dict[AtomKind, str]] = {
    "functional": "functional",
    "inverse_functional": "inverse-functional",
    "out_degree": "out-degree",
    "in_degree": "in-degree",
    "acyclic": "acyclic",
}


def _require_iri(value: str, what: str) -> str:
    if not _IRI.match(value):
        raise ValueError(f"{what} is not a usable IRI: {value!r}")
    return value


def _bounds(atom: Atom) -> str:
    if atom.lo < 0 or (atom.hi is not None and atom.hi < atom.lo):
        raise ValueError(f"degree bounds out of order: [{atom.lo}, {atom.hi}]")
    parts = []
    if atom.lo > 0:
        parts.append(f"sh:minCount {atom.lo}")
    if atom.hi is not None:
        parts.append(f"sh:maxCount {atom.hi}")
    if not parts:
        raise ValueError("a degree atom needs a lower bound above 0 or an upper bound")
    return " ; ".join(parts)


def generate(edge_iri: str, atoms: tuple[Atom, ...], shape_iri: str, target_class_iri: str) -> str:
    """Return a Turtle document holding one node shape for ``edge_iri`` under ``atoms``.

    The node shape is ``shape_iri``. Each Core atom becomes a named property shape
    ``<shape_iri>-<atom>``; ``acyclic`` becomes a SPARQL constraint on the node shape.

    Raises:
        ValueError: on a malformed IRI, a repeated atom kind, or unusable degree bounds.
    """
    edge = _require_iri(edge_iri, "edge IRI")
    shape = _require_iri(shape_iri, "shape IRI")
    target = _require_iri(target_class_iri, "target class IRI")
    kinds = [a.kind for a in atoms]
    if len(set(kinds)) != len(kinds):
        raise ValueError(f"an atom kind is repeated: {kinds}")

    property_shapes: list[str] = []
    property_refs: list[str] = []
    for atom in atoms:
        if atom.kind == "acyclic":
            continue
        name = f"<{shape}-{_SUFFIX[atom.kind]}>"
        property_refs.append(name)
        if atom.kind == "functional":
            path, constraint = f"<{edge}>", "sh:maxCount 1"
        elif atom.kind == "inverse_functional":
            path, constraint = f"[ sh:inversePath <{edge}> ]", "sh:maxCount 1"
        elif atom.kind == "out_degree":
            path, constraint = f"<{edge}>", _bounds(atom)
        else:
            path, constraint = f"[ sh:inversePath <{edge}> ]", _bounds(atom)
        property_shapes.append(f"{name} a sh:PropertyShape ; sh:path {path} ; {constraint} .")

    node_lines = [f"<{shape}> a sh:NodeShape ;", f"    sh:targetClass <{target}>"]
    if property_refs:
        node_lines[-1] += " ;"
        node_lines.append(f"    sh:property {', '.join(property_refs)}")
    if "acyclic" in kinds:
        node_lines[-1] += " ;"
        node_lines.append(
            "    sh:sparql [ a sh:SPARQLConstraint ;\n"
            f'        sh:message "Edge <{edge}> must not reach its own start." ;\n'
            f'        sh:select """SELECT $this WHERE {{ $this <{edge}>+ $this }}""" ]'
        )
    node_lines[-1] += " ."
    return "\n".join(
        ["@prefix sh: <http://www.w3.org/ns/shacl#> .", "", *node_lines, "", *property_shapes, ""]
    )


def _parse_atom(token: str) -> Atom:
    if token in ("functional", "inverse-functional", "acyclic"):
        return Atom(token.replace("-", "_"))  # type: ignore[arg-type]
    match = re.fullmatch(r"(out|in):(\d+):(\d+|\*)", token)
    if not match:
        raise ValueError(f"unknown atom {token!r}")
    hi = None if match[3] == "*" else int(match[3])
    return Atom("out_degree" if match[1] == "out" else "in_degree", int(match[2]), hi)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--edge", required=True, help="edge property IRI")
    parser.add_argument("--shape-iri", required=True)
    parser.add_argument("--target-class", required=True)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--shape", choices=sorted(NAMED_SHAPES))
    group.add_argument("--atoms", nargs="+", help="functional inverse-functional acyclic out:LO:HI in:LO:HI")
    args = parser.parse_args(argv)
    try:
        atoms = NAMED_SHAPES[args.shape] if args.shape else tuple(_parse_atom(t) for t in args.atoms)
        sys.stdout.write(generate(args.edge, atoms, args.shape_iri, args.target_class))
    except ValueError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
