---------------------------- MODULE CommitProtocol ----------------------------
(***************************************************************************)
(* 两种提交协议在崩溃下的对比。守 I-3（原子可见）与 I-7（已提交状态满足约束）。 *)
(*                                                                         *)
(* undo  先写后查、失败补偿的协议，在模型里作对照：写一行 PENDING，         *)
(*       逐条写图，全部写完才做提交期检查，不过就按后进先出补偿。            *)
(*       补偿数据只在内存里。崩溃后由对账器处理 PENDING 行。                 *)
(* redo  裁决先于效果。先判，判过了把事务追加进日志，这次追加就是提交点；     *)
(*       然后把日志物化到图。崩溃后只需要从水位继续重做。                    *)
(*                                                                         *)
(* 每个事务有两条写，图存储没有多语句事务，所以两条写是两步。                 *)
(* Bad 里的事务通不过提交期检查（例如拓扑约束），但通得过应用前的检查。       *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Tx, Bad, Mode, Revalidate, AtomicApply

ASSUME Bad \subseteq Tx
ASSUME Mode \in {"undo", "redo"}
ASSUME Revalidate \in BOOLEAN
ASSUME AtomicApply \in BOOLEAN

VARIABLES
    graph,  \* 图存储里现有的写
    row,    \* undo：每个事务的 ChangeLog 行状态
    pc,     \* 每个事务协调者的易失进度
    log,    \* redo：已提交事务的序列
    wm,     \* redo：已物化的日志条数
    mp      \* redo：物化器的易失进度，当前位置已写了几条

vars == <<graph, row, pc, log, wm, mp>>

Writes(t) == {<<t, 1>>, <<t, 2>>}
InFlight(t) == pc[t] \notin {"idle", "done", "crashed"}
Logged(t) == \E i \in 1..Len(log) : log[i] = t
Committed(t) == IF Mode = "undo" THEN row[t] = "applied" ELSE Logged(t)
LogWrites(n) == UNION {Writes(log[i]) : i \in 1..n}

Init ==
    /\ graph = {}
    /\ row = [t \in Tx |-> "none"]
    /\ pc = [t \in Tx |-> "idle"]
    /\ log = <<>>
    /\ wm = 0
    /\ mp = 0

-----------------------------------------------------------------------------
(* undo *)

Begin(t) ==
    /\ Mode = "undo" /\ pc[t] = "idle"
    /\ row' = [row EXCEPT ![t] = "pending"]
    /\ pc' = [pc EXCEPT ![t] = "p0"]
    /\ UNCHANGED <<graph, log, wm, mp>>

Write(t, from, to, part) ==
    /\ Mode = "undo" /\ pc[t] = from
    /\ graph' = graph \cup {<<t, part>>}
    /\ pc' = [pc EXCEPT ![t] = to]
    /\ UNCHANGED <<row, log, wm, mp>>

Check(t) ==
    /\ Mode = "undo" /\ pc[t] = "p2"
    /\ IF t \in Bad
         THEN /\ pc' = [pc EXCEPT ![t] = "c2"]
              /\ UNCHANGED row
         ELSE /\ row' = [row EXCEPT ![t] = "applied"]
              /\ pc' = [pc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<graph, log, wm, mp>>

Compensate(t, from, to, part) ==
    /\ Mode = "undo" /\ pc[t] = from
    /\ graph' = graph \ {<<t, part>>}
    /\ pc' = [pc EXCEPT ![t] = to]
    /\ UNCHANGED <<row, log, wm, mp>>

MarkReverted(t) ==
    /\ Mode = "undo" /\ pc[t] = "c0"
    /\ row' = [row EXCEPT ![t] = "reverted"]
    /\ pc' = [pc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<graph, log, wm, mp>>

(* 进程崩溃：在途事务的内存进度与补偿栈丢失，图与 ChangeLog 行留下。 *)
Crash ==
    /\ \E t \in Tx : InFlight(t)
    /\ pc' = [t \in Tx |-> IF InFlight(t) THEN "crashed" ELSE pc[t]]
    /\ UNCHANGED <<graph, row, log, wm, mp>>

(* 对账器拾起无主的 PENDING 行。不重校验时前向再应用一遍并置 APPLIED。 *)
(* 重校验时把通不过的行置 FAILED，但它没有补偿数据，清不掉图上已有的写。 *)
Reconcile(t) ==
    /\ Mode = "undo" /\ pc[t] = "crashed" /\ row[t] = "pending"
    /\ IF Revalidate /\ t \in Bad
         THEN /\ row' = [row EXCEPT ![t] = "failed"]
              /\ UNCHANGED graph
         ELSE /\ row' = [row EXCEPT ![t] = "applied"]
              /\ graph' = graph \cup Writes(t)
    /\ pc' = [pc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<log, wm, mp>>

-----------------------------------------------------------------------------
(* redo *)

(* 一个租户一个写者：只有物化追平时才裁决下一个事务。裁决与追加是一步。 *)
Decide(t) ==
    /\ Mode = "redo" /\ pc[t] = "idle" /\ wm = Len(log)
    /\ IF t \in Bad
         THEN UNCHANGED log
         ELSE log' = Append(log, t)
    /\ pc' = [pc EXCEPT ![t] = "done"]
    /\ UNCHANGED <<graph, row, wm, mp>>

MatAtomic ==
    /\ Mode = "redo" /\ AtomicApply /\ wm < Len(log)
    /\ graph' = graph \cup Writes(log[wm + 1])
    /\ wm' = wm + 1
    /\ UNCHANGED <<row, pc, log, mp>>

MatPart1 ==
    /\ Mode = "redo" /\ ~AtomicApply /\ wm < Len(log) /\ mp = 0
    /\ graph' = graph \cup {<<log[wm + 1], 1>>}
    /\ mp' = 1
    /\ UNCHANGED <<row, pc, log, wm>>

MatPart2 ==
    /\ Mode = "redo" /\ ~AtomicApply /\ wm < Len(log) /\ mp = 1
    /\ graph' = graph \cup {<<log[wm + 1], 2>>}
    /\ wm' = wm + 1
    /\ mp' = 0
    /\ UNCHANGED <<row, pc, log>>

(* 物化器崩溃：易失进度丢失，图上留着半条。恢复就是从水位重做，写是幂等的。 *)
MatCrash ==
    /\ Mode = "redo" /\ mp = 1
    /\ mp' = 0
    /\ UNCHANGED <<graph, row, pc, log, wm>>

-----------------------------------------------------------------------------

Next ==
    \/ \E t \in Tx :
        \/ Begin(t)
        \/ Write(t, "p0", "p1", 1)
        \/ Write(t, "p1", "p2", 2)
        \/ Check(t)
        \/ Compensate(t, "c2", "c1", 2)
        \/ Compensate(t, "c1", "c0", 1)
        \/ MarkReverted(t)
        \/ Reconcile(t)
        \/ Decide(t)
    \/ Crash
    \/ MatAtomic
    \/ MatPart1
    \/ MatPart2
    \/ MatCrash

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(MatAtomic)
    /\ WF_vars(MatPart1)
    /\ SF_vars(MatPart2)

-----------------------------------------------------------------------------
(* 性质 *)

TypeOK ==
    /\ graph \subseteq (Tx \X {1, 2})
    /\ row \in [Tx -> {"none", "pending", "applied", "reverted", "failed"}]
    /\ wm \in 0..Len(log)
    /\ mp \in {0, 1}

(* 通不过提交期检查的事务永远不会成为已提交。 *)
NoBadCommitted == \A t \in Bad : ~Committed(t)

(* 图里看得见的每一条写都属于已提交的事务。 *)
NoUncommittedVisible == \A w \in graph : Committed(w[1])

Quiescent ==
    /\ \A t \in Tx : pc[t] \in {"idle", "done"}
    /\ Mode = "redo" => (wm = Len(log) /\ mp = 0)

(* 没有在途工作时，图恰好是全部已提交事务的写，不多不少。 *)
QuiescentAtomic ==
    Quiescent => graph = UNION {Writes(t) : t \in {x \in Tx : Committed(x)}}

(* redo：图恒等于日志前缀的物化。 *)
PrefixExact == Mode = "redo" => graph = LogWrites(wm)

(* redo：物化不原子时，图夹在两个相邻前缀之间。 *)
PrefixBounded ==
    Mode = "redo" =>
        /\ LogWrites(wm) \subseteq graph
        /\ graph \subseteq LogWrites(IF wm < Len(log) THEN wm + 1 ELSE wm)

(* redo：物化最终追平日志并保持追平。 *)
Converges == <>[](wm = Len(log))

=============================================================================
