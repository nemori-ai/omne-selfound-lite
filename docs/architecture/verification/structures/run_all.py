"""Run every Alloy command and compare the outcome with the expectation.

A `check` that is expected to be SAT has a counterexample: it shows the property
can fail, either under the current semantics or once a rule is removed.

Run:
    uv run --no-project --python 3.12 python run_all.py
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).parent

EXPECTED = {
    "EffectiveConstraints.als": {
        "OverrideKeepsBaseline": ("SAT", "覆盖语义：一条 WARNING 级的显式规格顶掉派生的 ERROR 级规格，带环的森林被接纳"),
        "ConjunctionKeepsBaseline": ("UNSAT", "合取语义：被接纳的图一定满足派生基线"),
        "ConjunctionAtLeastAsStrict": ("UNSAT", "合取语义接纳的，覆盖语义也接纳；反过来不成立"),
        "nonTrivialForest": ("SAT", "模型不空：存在有边、满足基线、带显式规格的实例"),
    },
    "Structure.als": {
        "AdmissionConfinesReach": ("UNSAT", "边与端点同租户、派生不跨租户时，可达不出租户"),
        "ReachConfinedWithoutAdmission": ("SAT", "去掉准入规则就有跨租户可达"),
        "WellFoundedAllEffectiveGrounded": ("UNSAT", "派生无环、全部有效、派生元素都有来源时，全部有根"),
        "DepthOneActiveNecessary": ("UNSAT", "深度一规则是必要条件，不会错拒"),
        "DepthOneActiveSufficient": ("SAT", "深度一规则不充分：互相派生的环通过它却没有根"),
        "DepthOneToRawSufficient": ("UNSAT", "「直接来源必须是原始证据」是充分条件"),
        "DepthOneToRawNecessary": ("SAT", "但它不必要：深度二才到证据的元素有根却通不过"),
        "someGroundedChain": ("SAT", "模型不空：存在深度大于一的有根派生链"),
    },
}


OUT = HERE / "out"


def run_model(model: str) -> dict[str, str]:
    with tempfile.TemporaryDirectory() as out:
        proc = subprocess.run(
            ["alloy", "exec", "-q", "-f", "-t", "text", "-c", "*", "-o", out, model],
            cwd=HERE, capture_output=True, text=True, timeout=600,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"alloy failed on {model}: {proc.stdout}{proc.stderr}")
        receipt = json.loads((Path(out) / "receipt.json").read_text())
        outcomes = {}
        for name, command in receipt["commands"].items():
            solved = any(solution.get("instances") for solution in command.get("solution", []))
            outcomes[name] = "SAT" if solved else "UNSAT"
        witness = Path(out) / "OverrideKeepsBaseline-solution-0.txt"
        if witness.exists():
            OUT.mkdir(exist_ok=True)
            (OUT / "OverrideKeepsBaseline.counterexample.txt").write_text(witness.read_text())
        return outcomes


def main() -> int:
    rows = []
    mismatches = 0
    for model, expected in EXPECTED.items():
        outcomes = run_model(model)
        if set(outcomes) != set(expected):
            raise RuntimeError(f"{model}: commands {sorted(outcomes)} differ from expected {sorted(expected)}")
        for name, (want, meaning) in expected.items():
            got = outcomes[name]
            ok = got == want
            mismatches += 0 if ok else 1
            rows.append((model, name, want, got, ok, meaning))
            print(f"{'PASS' if ok else 'FAIL'}  {model}:{name} expected {want}, got {got}")
    table = ["| 模型 | 命令 | 预期 | 实际 | 含义 |", "| --- | --- | --- | --- | --- |"]
    for model, name, want, got, ok, meaning in rows:
        table.append(f"| `{model}` | `{name}` | {want} | {got}（{'一致' if ok else '不一致'}） | {meaning} |")
    OUT.mkdir(exist_ok=True)
    report = (
        "# Alloy 结果\n\n复跑：`uv run --no-project --python 3.12 python run_all.py`。Alloy 6.2.0，默认求解器 SAT4J。\n\n"
        "`check` 的 SAT 表示找到反例，UNSAT 表示在给定范围内没有反例。`run` 的 SAT 表示模型不空。\n"
        "`OverrideKeepsBaseline` 的反例实例存为 `out/OverrideKeepsBaseline.counterexample.txt`。\n\n"
        + "\n".join(table) + f"\n\n共 {len(rows)} 条命令，{len(rows) - mismatches} 条与预期一致。\n"
    )
    (OUT / "RESULTS.md").write_text(report)
    print("\n" + report)
    print(f"commands={len(rows)} mismatches={mismatches}")
    return 1 if mismatches else 0


if __name__ == "__main__":
    sys.exit(main())
