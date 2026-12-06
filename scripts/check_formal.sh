#!/usr/bin/env bash
# Reruns every machine-checked formal artifact and fails if any of them fails.
#
# Usage:
#   scripts/check_formal.sh
#
# Tools and where to get them:
#   Lean 4.36.0 with lake   installed through elan; the toolchain file in
#                           docs/architecture/verification/algebra pins the version.
#   TLC 2.19                tla2tools.jar at /opt/tlaplus/tla2tools.jar, or wherever
#                           TLA2TOOLS_JAR points, run with Java 21.
#   Alloy 6.2.0             the `alloy` command on PATH, run with Java 21.
#   Python 3.12 and uv      the Python artifacts run in throwaway environments through
#                           `uv run --no-project`, which fetches pyshacl 0.40.2,
#                           rdflib 7.6.0, owlrl 7.6.2 and z3-solver 5.5.0 on first use.
#
# Each artifact writes its records under its own `out/` directory, which is ignored.

set -u -o pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
verification="$root/docs/architecture/verification"
failed=()

run() {
    local name="$1" dir="$2"
    shift 2
    echo "== $name"
    if ! (cd "$dir" && "$@"); then
        failed+=("$name")
    fi
}

lean_build() {
    local log
    log="$(mktemp)"
    lake build 2>&1 | tee "$log"
    local status=${PIPESTATUS[0]}
    if grep -qE "declaration uses|error:" "$log"; then
        status=1
    fi
    rm -f "$log"
    return "$status"
}

py() { uv run --no-project --python 3.12 "$@"; }

run "lean: algebra" "$verification/algebra" lean_build
run "tla+: protocols" "$verification/protocols" py python run_all.py
run "alloy: structures" "$verification/structures" py python run_all.py
run "owl and shacl: metamodel" "$verification/metamodel/owl" \
    py --with pyshacl --with rdflib --with owlrl python validate.py
run "smt: evolution" "$verification/evolution" \
    py --with z3-solver python evolution_classifier.py

if [ "${#failed[@]}" -gt 0 ]; then
    echo "FAILED: ${failed[*]}" >&2
    exit 1
fi
echo "all formal artifacts passed"
