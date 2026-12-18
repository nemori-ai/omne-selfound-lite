#!/usr/bin/env python3
"""Check that every storage adapter runs the conformance suite of each role it takes.

A storage port is a promise every backend makes the same way, and the suites
in rust/crates/engram-conformance are that promise written as cases. An
adapter that takes a role without running the role's suite makes the promise
unchecked. This check finds, in each crate under rust/crates, the roles its
sources implement (`impl <Port> for <Type>`) and requires the crate's own
tests to invoke that role's suite (`engram_conformance::<role>!(tests; ...)`).

An adapter also publishes a declaration, and the composition trusts what it
says: a backend is given a role only when its declaration lists the role
under `conformance`. So the declaration must say exactly what is so: the
roles it lists are the roles whose suites the crate runs.

The kernel makes a promise of the same kind in the other direction: a host
builds envelopes, a kind by its name and a payload as data, and never one of
the kernel's own per-kind types. So no crate outside the kernel may name one
of those types, and the kernel may not export them.

One line per crate and role, PASS or FAIL.

Usage:
    python3 scripts/check_conformance.py

Exit code 0 when every role an adapter takes is covered, 1 otherwise.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "rust" / "crates"

# The port a source implements, and the suite its crate's tests must run.
SUITES = {
    "LogStore": "log_port",
    "StateStore": "state_port",
    "ContentStore": "content_port",
    "BlobStore": "blob_port",
    "KeywordIndex": "keyword_port",
    "KeyStore": "keys_port",
}
# The role each port serves. The content role is split: the data plane
# implements ContentStore over a content backend's BlobStore, so a crate
# takes the content role by implementing either port.
PORT_ROLES = {
    "LogStore": "Log",
    "StateStore": "State",
    "ContentStore": "Content",
    "BlobStore": "Content",
    "KeywordIndex": "Sideband",
    "KeyStore": "Keys",
}
IMPLEMENTS = re.compile(r"\bimpl\s+(" + "|".join(SUITES) + r")\s+for\s+(\w+)")
DECLARED = re.compile(r"\bconformance\s*:\s*&\[([^\]]*)\]")


def without_comments(source: str) -> str:
    """The source with line comments removed, so prose cannot stand in for code."""
    return "\n".join(line.split("//", 1)[0] for line in source.splitlines())


def roles_taken(crate: Path) -> dict[str, list[str]]:
    """Port name to the types of `crate` that implement it."""
    taken: dict[str, list[str]] = {}
    for source in sorted((crate / "src").rglob("*.rs")):
        code = without_comments(source.read_text(encoding="utf-8"))
        for port, implementer in IMPLEMENTS.findall(code):
            taken.setdefault(port, []).append(implementer)
    return taken


def suites_run(crate: Path) -> set[str]:
    """The suites the tests of `crate` invoke as tests."""
    run = set()
    for test in sorted((crate / "tests").rglob("*.rs")):
        code = without_comments(test.read_text(encoding="utf-8"))
        for suite in SUITES.values():
            if re.search(rf"\bengram_conformance::{suite}!\s*\(\s*tests\s*;", code):
                run.add(suite)
    return run


def declared(crate: Path) -> set[str] | None:
    """The ports whose suites the crate's declaration says it passes, if it has one."""
    for source in sorted((crate / "src").rglob("*.rs")):
        code = without_comments(source.read_text(encoding="utf-8"))
        if "BackendDeclaration {" not in code:
            continue
        found = DECLARED.search(code)
        if found is not None:
            return set(re.findall(r"Role::(\w+)", found.group(1)))
    return None


def misdeclared(crates: Path) -> list[tuple[str, list[str], list[str]]]:
    """(crate, ports declared without the role taken, ports taken without being declared)."""
    wrong = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        taken = {PORT_ROLES[port] for port in roles_taken(crate)}
        says = declared(crate)
        if says is None:
            if taken:
                wrong.append((crate.name, [], sorted(taken)))
            continue
        if says != taken:
            wrong.append((crate.name, sorted(says - taken), sorted(taken - says)))
    return wrong


# The kernel's own types for each mutation kind. A host builds an envelope
# and nothing else; these stay inside the kernel.
KERNEL = "engram-kernel"
KIND_TYPES = ("MutationKind", "Payload", "DerivationClaim", "CitationClaim", "Resolved")
EXPORTED = re.compile(
    r"^\s*pub\s+(?:struct|enum|type|use)\b[^;{]*\b(" + "|".join(KIND_TYPES) + r")\b"
    r"|^\s*pub\s+mod\s+(kinds)\b",
    re.M,
)
FROM_KERNEL = re.compile(r"\bengram_kernel::(?:\{[^}]*\}|\w+(?:::\w+)*)")


def kinds_leaked(crates: Path) -> list[tuple[str, str]]:
    """(crate, name) for every per-kind kernel type a host crate names, and
    for every one the kernel exports."""
    leaked = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        for source in sorted((crate / "src").rglob("*.rs")):
            text = without_comments(source.read_text(encoding="utf-8"))
            if crate.name == KERNEL:
                leaked += [
                    (crate.name, f"exports {kind or module}")
                    for kind, module in EXPORTED.findall(text)
                ]
                continue
            for reference in FROM_KERNEL.findall(text):
                names = set(re.findall(r"\w+", reference)) & {*KIND_TYPES, "kinds"}
                leaked += [(crate.name, name) for name in sorted(names)]
    return leaked


def findings(crates: Path) -> list[tuple[str, str, list[str], bool]]:
    """(crate, port, implementers, covered) for every role an adapter takes."""
    found = []
    for crate in sorted(path for path in crates.iterdir() if (path / "src").is_dir()):
        run = suites_run(crate)
        for port, implementers in sorted(roles_taken(crate).items()):
            found.append((crate.name, port, implementers, SUITES[port] in run))
    return found


def main() -> int:
    found = findings(CRATES)
    for crate, port, implementers, covered in found:
        types = ", ".join(implementers)
        print(
            f"{'PASS' if covered else 'FAIL'}  {crate}: {port} ({types}) "
            f"{'runs' if covered else 'does not run'} engram_conformance::{SUITES[port]}!"
        )
    if not found:
        print("FAIL  no adapter implements a storage port: the check looked at nothing")
        return 1
    wrong = misdeclared(CRATES)
    for crate, only_declared, only_taken in wrong:
        print(
            f"FAIL  {crate}: its declaration's `conformance` does not match the roles it takes"
            + (
                f"; declared but not implemented: {', '.join(only_declared)}"
                if only_declared
                else ""
            )
            + (f"; implemented but not declared: {', '.join(only_taken)}" if only_taken else "")
        )
    if not wrong:
        print("PASS  every adapter's declaration lists the roles it takes, no more and no fewer")
    leaked = kinds_leaked(CRATES)
    for crate, name in leaked:
        print(f"FAIL  {crate}: per-kind kernel type outside the kernel: {name}")
    if not leaked:
        print("PASS  no crate outside the kernel names a per-kind kernel type")
    return 1 if wrong or leaked or any(not covered for *_, covered in found) else 0


if __name__ == "__main__":
    sys.exit(main())
