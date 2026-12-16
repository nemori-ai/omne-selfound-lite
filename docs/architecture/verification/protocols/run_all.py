"""Run every TLC configuration and compare the outcome with the expectation.

Each row names a spec, its constants, the properties to check, and what TLC
must report: no error, or a violation of one named property. A row that is
expected to fail is evidence that the property can fail.

Run:
    uv run --no-project --python 3.12 python run_all.py

The jar is read from TLA2TOOLS_JAR, or from /opt/tlaplus/tla2tools.jar when the
variable is unset. A missing jar exits 2 before any case runs. A case TLC could
not run at all is reported as `tool-error` with the end of its output, so it is
never mistaken for a model result.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

TLA_JAR = os.environ.get("TLA2TOOLS_JAR", "/opt/tlaplus/tla2tools.jar")
ERROR_TAIL = 15
HERE = Path(__file__).parent


@dataclass(frozen=True)
class Case:
    spec: str
    name: str
    constants: dict[str, str]
    invariants: tuple[str, ...] = ()
    properties: tuple[str, ...] = ()
    violates: str | None = None
    guards: str = ""
    constraint: str | None = None
    extra: dict[str, str] = field(default_factory=dict)


CASES = [
    Case("CommitProtocol", "undo", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"undo"', "Revalidate": "FALSE", "AtomicApply": "TRUE"},
         invariants=("TypeOK", "NoBadCommitted"), violates="NoBadCommitted",
         guards="先写后查：崩溃使没过提交期检查的事务被对账器补成已提交"),
    Case("CommitProtocol", "undo_revalidate_ok", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"undo"', "Revalidate": "TRUE", "AtomicApply": "TRUE"},
         invariants=("TypeOK", "NoBadCommitted"),
         guards="对账器重校验之后，坏事务不再被提交"),
    Case("CommitProtocol", "undo_revalidate_leftover", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"undo"', "Revalidate": "TRUE", "AtomicApply": "TRUE"},
         invariants=("QuiescentAtomic",), violates="QuiescentAtomic",
         guards="但补偿数据已随崩溃丢失，图上留着清不掉的半个事务"),
    Case("CommitProtocol", "undo_dirty", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"undo"', "Revalidate": "TRUE", "AtomicApply": "TRUE"},
         invariants=("NoUncommittedVisible",), violates="NoUncommittedVisible",
         guards="先写后查：未提交的写对读者可见"),
    Case("CommitProtocol", "redo", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"redo"', "Revalidate": "FALSE", "AtomicApply": "TRUE"},
         invariants=("TypeOK", "NoBadCommitted", "NoUncommittedVisible", "QuiescentAtomic", "PrefixExact", "PrefixBounded"),
         properties=("Converges",),
         guards="裁决先于效果：I-3、I-7 成立，物化收敛"),
    Case("CommitProtocol", "redo_nonatomic", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"redo"', "Revalidate": "FALSE", "AtomicApply": "FALSE"},
         invariants=("TypeOK", "NoBadCommitted", "NoUncommittedVisible", "QuiescentAtomic", "PrefixBounded"),
         properties=("Converges",),
         guards="物化不原子并且会崩溃时，已提交性与收敛仍成立"),
    Case("CommitProtocol", "redo_three", {"Tx": "{t1, t2, t3}", "Bad": "{t3}", "Mode": '"redo"', "Revalidate": "FALSE", "AtomicApply": "TRUE"},
         invariants=("TypeOK", "NoBadCommitted", "NoUncommittedVisible", "QuiescentAtomic", "PrefixExact", "PrefixBounded"),
         properties=("Converges",),
         guards="同上，三个事务、两个好事务，排除小模型的空真"),
    Case("CommitProtocol", "redo_nonatomic_three", {"Tx": "{t1, t2, t3}", "Bad": "{t3}", "Mode": '"redo"', "Revalidate": "FALSE", "AtomicApply": "FALSE"},
         invariants=("TypeOK", "NoBadCommitted", "NoUncommittedVisible", "QuiescentAtomic", "PrefixBounded"),
         properties=("Converges",),
         guards="同上，三个事务、物化不原子并且会崩溃"),
    Case("CommitProtocol", "redo_nonatomic_exact", {"Tx": "{t1, t2}", "Bad": "{t2}", "Mode": '"redo"', "Revalidate": "FALSE", "AtomicApply": "FALSE"},
         invariants=("PrefixExact",), violates="PrefixExact",
         guards="物化不原子时读者会看到半条，所以读侧要靠水位栅栏"),
    Case("ProjectionGate", "bus_stale_read", {"N": "2", "Delivery": '"bus"', "Gate": '"flag"'},
         invariants=("TypeOK", "ReadSound"), violates="ReadSound",
         guards="进程内总线投递加标志读门：读被放行却看不到自己写的"),
    Case("ProjectionGate", "bus_lost", {"N": "2", "Delivery": '"bus"', "Gate": '"flag"'},
         invariants=("QuiescentComplete",), violates="QuiescentComplete",
         guards="事件超时被丢，视图永久缺一条"),
    Case("ProjectionGate", "ledger_flag", {"N": "2", "Delivery": '"ledger"', "Gate": '"flag"'},
         invariants=("ReadSound",), violates="ReadSound",
         guards="有持久账本但读门只看标志：最终一致，读己之写仍不成立"),
    Case("ProjectionGate", "ledger_watermark", {"N": "3", "Delivery": '"ledger"', "Gate": '"watermark"'},
         invariants=("TypeOK", "ReadSound", "ViewIsPrefix", "QuiescentComplete"),
         properties=("EventuallyCaughtUp",),
         guards="账本加水位读门：I-13、I-14 成立"),
    Case("LeaseFence", "fenced", {"Worker": "{w1, w2}", "MaxEpoch": "3", "Fenced": "TRUE"},
         invariants=("AcceptedAtMostOnce", "NoStaleAccept"),
         guards="围栏完成：完成至多被接受一次"),
    Case("LeaseFence", "unfenced", {"Worker": "{w1, w2}", "MaxEpoch": "3", "Fenced": "FALSE"},
         invariants=("AcceptedAtMostOnce",), violates="AcceptedAtMostOnce",
         guards="没有围栏：过期持有者的完成被重复接受"),
    Case("LeaseFence", "fenced_side_effect", {"Worker": "{w1, w2}", "MaxEpoch": "3", "Fenced": "TRUE"},
         invariants=("ExecutedAtMostOnce",), violates="ExecutedAtMostOnce",
         guards="围栏守不住账本之外的副作用，接收方必须按幂等键去重"),
    Case("Activation", "atomic_checked", {"Changeset": "{c1, c2}", "AtomicFlip": "TRUE", "CheckBase": "TRUE"},
         invariants=("ActiveConformant", "NoStaleDisplacement"), properties=("AllEventuallyCommitted",),
         guards="原子翻转加版本核对：I-9 成立，重试收敛"),
    Case("Activation", "atomic_unchecked", {"Changeset": "{c1, c2}", "AtomicFlip": "TRUE", "CheckBase": "FALSE"},
         invariants=("NoStaleDisplacement",), violates="NoStaleDisplacement",
         guards="不核对所基于的版本：过期的激活顶替了生效定义"),
    Case("Activation", "nonatomic", {"Changeset": "{c1, c2}", "AtomicFlip": "FALSE", "CheckBase": "TRUE"},
         invariants=("ActiveConformant",), violates="ActiveConformant",
         guards="两个指针分两步翻：半激活的一对对读者可见"),
    Case("Reclaim", "baseline_first", {"Order": '"baseline_record_delete"', "Durable": "TRUE", "Hold": "TRUE", "MaxCrash": "3"},
         invariants=("TypeOK", "SourceAlways", "BackupWhole"), properties=("Finishes",),
         guards="先落盘基线，再追加回收记录，最后删前缀：任何一步崩溃都有完整的来源，回收做得完"),
    Case("Reclaim", "record_first", {"Order": '"record_baseline_delete"', "Durable": "TRUE", "Hold": "TRUE", "MaxCrash": "3"},
         invariants=("SourceAlways",), violates="SourceAlways",
         guards="先追加回收记录：记录指着一份还不存在的基线"),
    Case("Reclaim", "delete_first", {"Order": '"baseline_delete_record"', "Durable": "TRUE", "Hold": "TRUE", "MaxCrash": "3"},
         invariants=("SourceAlways",), violates="SourceAlways",
         guards="先删前缀：崩溃后前缀缺了一段，而日志里没有回收记录"),
    Case("Reclaim", "baseline_not_synced", {"Order": '"baseline_record_delete"', "Durable": "FALSE", "Hold": "TRUE", "MaxCrash": "3"},
         invariants=("SourceAlways",), violates="SourceAlways",
         guards="基线没落盘就追加记录：崩溃带走基线，记录还在"),
    Case("Reclaim", "no_backup_hold", {"Order": '"baseline_record_delete"', "Durable": "TRUE", "Hold": "FALSE", "MaxCrash": "3"},
         invariants=("BackupWhole",), violates="BackupWhole",
         guards="删前缀不看备份：正在读前缀的备份拷到缺了一段的日志"),
]


def write_cfg(case: Case, path: Path) -> None:
    lines = ["SPECIFICATION Spec", "CONSTANTS"]
    lines += [f"    {key} = {value}" for key, value in case.constants.items()]
    lines += [f"INVARIANT {name}" for name in case.invariants]
    lines += [f"PROPERTY {name}" for name in case.properties]
    path.write_text("\n".join(lines) + "\n")


def run_case(case: Case) -> tuple[str, str]:
    cfg_dir = HERE / "out"
    cfg_dir.mkdir(exist_ok=True)
    cfg = cfg_dir / f"{case.spec}.{case.name}.cfg"
    write_cfg(case, cfg)
    with tempfile.TemporaryDirectory() as meta:
        proc = subprocess.run(
            ["java", "-XX:+UseParallelGC", "-cp", TLA_JAR, "tlc2.TLC", "-deadlock", "-workers", "1",
             "-metadir", meta, "-config", str(cfg), f"{case.spec}.tla"],
            cwd=HERE, capture_output=True, text=True, timeout=600,
        )
    out = proc.stdout + proc.stderr
    (cfg_dir / f"{case.spec}.{case.name}.log").write_text(out)
    states = re.search(r"(\d+) distinct states found", out)
    distinct = states.group(1) if states else "?"
    violated = re.search(r"Invariant (\w+) is violated", out)
    if violated:
        return f"violates {violated.group(1)}", distinct
    if "Temporal properties were violated" in out:
        return "violates temporal", distinct
    if "No error has been found" in out:
        return "holds", distinct
    tail = "\n".join(out.strip().splitlines()[-ERROR_TAIL:])
    print(f"tool-error in {case.spec}.{case.name} (exit {proc.returncode}):\n{tail}", file=sys.stderr)
    return "tool-error", distinct


def main() -> int:
    if not Path(TLA_JAR).is_file():
        print(f"FAIL  tla2tools.jar not found at {TLA_JAR}; set TLA2TOOLS_JAR", file=sys.stderr)
        return 2
    rows = []
    failures = 0
    for case in CASES:
        actual, distinct = run_case(case)
        expected = f"violates {case.violates}" if case.violates else "holds"
        ok = actual == expected
        failures += 0 if ok else 1
        rows.append((case, expected, actual, distinct, ok))
        print(f"{'PASS' if ok else 'FAIL'}  {case.spec}.{case.name}: expected {expected}, got {actual} ({distinct} states)")
    table = ["| 规格 | 配置 | 检查的性质 | 预期 | 实际 | 状态数 | 说明 |", "| --- | --- | --- | --- | --- | --- | --- |"]
    for case, expected, actual, distinct, ok in rows:
        checked = ", ".join(case.invariants + case.properties)
        mark = "一致" if ok else "不一致"
        table.append(f"| `{case.spec}` | `{case.name}` | {checked} | {expected} | {actual}（{mark}） | {distinct} | {case.guards} |")
    report = (
        "# TLC 结果\n\n复跑：`uv run --no-project --python 3.12 python run_all.py`。配置与日志在 `out/`。\n\n"
        "预期为 violates 的行是「这条性质会失败」的证据：它们对应对照协议的缺口，或被有意去掉的保护。\n\n"
        + "\n".join(table) + f"\n\n共 {len(rows)} 项，{len(rows) - failures} 项与预期一致。\n"
    )
    (HERE / "out" / "RESULTS.md").write_text(report)
    print("\n" + report)
    print(f"cases={len(rows)} mismatches={failures}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
