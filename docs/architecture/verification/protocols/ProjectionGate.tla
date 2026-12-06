---------------------------- MODULE ProjectionGate ----------------------------
(***************************************************************************)
(* 旁路投影与读门。守 I-13（旁路视图是日志前缀的函数）与 I-14（就绪如实）。  *)
(*                                                                         *)
(* Delivery                                                                *)
(*   "bus"     提交后把事件放进进程内总线。处理器超时，事件就被丢弃，        *)
(*             没有重试、死信或计数。这是经进程内总线投递的通路。          *)
(*   "ledger"  投影器按水位从持久日志里取下一条。失败就是没前进，下次再取。  *)
(* Gate                                                                    *)
(*   "flag"       读门只看一个状态标志，而标志恒为已物化。                   *)
(*   "watermark"  读带着提交回执里的位置令牌，水位不低于令牌才放行。         *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS N, Delivery, Gate

ASSUME N \in Nat \ {0}
ASSUME Delivery \in {"bus", "ledger"}
ASSUME Gate \in {"flag", "watermark"}

VARIABLES
    head,     \* 已提交的日志条数
    queue,    \* bus：在途事件
    applied,  \* 旁路视图里已有的日志条目
    wm,       \* ledger：连续水位
    stale     \* 是否曾经有一次被放行的读没看到它令牌以内的全部条目

vars == <<head, queue, applied, wm, stale>>

Init ==
    /\ head = 0
    /\ queue = {}
    /\ applied = {}
    /\ wm = 0
    /\ stale = FALSE

Commit ==
    /\ head < N
    /\ head' = head + 1
    /\ queue' = IF Delivery = "bus" THEN queue \cup {head + 1} ELSE queue
    /\ UNCHANGED <<applied, wm, stale>>

BusDeliver(i) ==
    /\ Delivery = "bus" /\ i \in queue
    /\ applied' = applied \cup {i}
    /\ queue' = queue \ {i}
    /\ UNCHANGED <<head, wm, stale>>

BusTimeout(i) ==
    /\ Delivery = "bus" /\ i \in queue
    /\ queue' = queue \ {i}
    /\ UNCHANGED <<head, applied, wm, stale>>

LedgerProject ==
    /\ Delivery = "ledger" /\ wm < head
    /\ applied' = applied \cup {wm + 1}
    /\ wm' = wm + 1
    /\ UNCHANGED <<head, queue, stale>>

(* 一次带令牌 t 的读。t 是调用方此前某次提交拿到的位置。 *)
Read(t) ==
    /\ t \in 1..head
    /\ \/ Gate = "flag"
       \/ Gate = "watermark" /\ wm >= t
    /\ stale' = (stale \/ ~((1..t) \subseteq applied))
    /\ UNCHANGED <<head, queue, applied, wm>>

Next ==
    \/ Commit
    \/ \E i \in 1..N : BusDeliver(i) \/ BusTimeout(i)
    \/ LedgerProject
    \/ \E t \in 1..N : Read(t)

Spec == Init /\ [][Next]_vars /\ WF_vars(LedgerProject)

-----------------------------------------------------------------------------

TypeOK ==
    /\ head \in 0..N
    /\ wm \in 0..head
    /\ applied \subseteq 1..head
    /\ queue \subseteq 1..head

(* 被放行的读从不陈旧：它看得到令牌以内的全部条目。 *)
ReadSound == ~stale

(* ledger：视图恰好是日志的前 wm 条。 *)
ViewIsPrefix == Delivery = "ledger" => applied = 1..wm

(* 没有在途工作时，视图是完整的。 *)
QuiescentComplete ==
    (queue = {} /\ (Delivery = "ledger" => wm = head)) => applied = 1..head

(* ledger：每个已提交的位置最终都被投影。 *)
EventuallyCaughtUp == []<>(wm = head)

=============================================================================
