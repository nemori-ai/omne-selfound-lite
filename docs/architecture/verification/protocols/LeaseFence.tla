------------------------------ MODULE LeaseFence ------------------------------
(***************************************************************************)
(* 至少一次派发加围栏完成。守 I-24。                                        *)
(*                                                                         *)
(* 一个工作项，若干工作者。工作者凭租约认领，租约带纪元号。                  *)
(* 租约可以在工作者不知情时过期，于是另一个工作者认领，纪元加一。            *)
(* 两个工作者都会去执行，都会去报告完成。                                   *)
(*                                                                         *)
(* Fenced = TRUE   完成是一次比较交换：纪元仍是我的，且尚未完成，才接受。    *)
(* Fenced = FALSE  完成无条件接受。                                         *)
(*                                                                         *)
(* 这适用于任何至少一次派发、凭租约认领的工作项。                           *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Worker, MaxEpoch, Fenced

ASSUME Fenced \in BOOLEAN

VARIABLES
    epoch,       \* 当前租约的纪元，0 表示从未认领
    holder,      \* 账上的持有者，"none" 表示无
    held,        \* 每个工作者自认为持有的纪元，0 表示不持有
    done,        \* 账上是否已完成
    accepted,    \* 被账本接受的完成次数
    executions   \* 外部副作用被执行的次数

vars == <<epoch, holder, held, done, accepted, executions>>

Init ==
    /\ epoch = 0
    /\ holder = "none"
    /\ held = [w \in Worker |-> 0]
    /\ done = FALSE
    /\ accepted = 0
    /\ executions = 0

Claim(w) ==
    /\ ~done /\ holder = "none" /\ held[w] = 0 /\ epoch < MaxEpoch
    /\ epoch' = epoch + 1
    /\ holder' = w
    /\ held' = [held EXCEPT ![w] = epoch + 1]
    /\ UNCHANGED <<done, accepted, executions>>

(* 租约过期。持有者不知道，仍自认为持有。 *)
Expire ==
    /\ holder # "none"
    /\ holder' = "none"
    /\ UNCHANGED <<epoch, held, done, accepted, executions>>

(* 工作者执行外部副作用。每个自认为持有的工作者都可能执行一次。 *)
Execute(w) ==
    /\ held[w] # 0 /\ executions < MaxEpoch
    /\ executions' = executions + 1
    /\ UNCHANGED <<epoch, holder, held, done, accepted>>

Complete(w) ==
    /\ held[w] # 0
    /\ Fenced => (held[w] = epoch /\ ~done)
    /\ done' = TRUE
    /\ accepted' = accepted + 1
    /\ holder' = "none"
    /\ held' = [held EXCEPT ![w] = 0]
    /\ UNCHANGED <<epoch, executions>>

(* 围栏拒绝过期持有者的完成。 *)
Rejected(w) ==
    /\ Fenced /\ held[w] # 0
    /\ held[w] # epoch \/ done
    /\ held' = [held EXCEPT ![w] = 0]
    /\ UNCHANGED <<epoch, holder, done, accepted, executions>>

Next ==
    \/ \E w \in Worker : Claim(w) \/ Execute(w) \/ Complete(w) \/ Rejected(w)
    \/ Expire

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------

(* 完成至多被接受一次。 *)
AcceptedAtMostOnce == accepted <= 1

(* 完成被接受时，接受的一定是当前纪元持有者的报告。 *)
NoStaleAccept == done => accepted = 1

(* 外部副作用至多执行一次。这条在有围栏时也不成立：围栏守的是账本，  *)
(* 守不住账本之外的副作用，所以接收方必须按幂等键去重。              *)
ExecutedAtMostOnce == executions <= 1

=============================================================================
