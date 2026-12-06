------------------------------ MODULE Activation ------------------------------
(***************************************************************************)
(* 模型演化的激活。守 I-9：每个域任一时刻恰有一个生效 covenant 与一个生效    *)
(* schema，二者互相符合；激活原子；过期的激活被拒；重试收敛。                *)
(*                                                                         *)
(* 每个 changeset 带一对草稿（covenant，schema），基于某个生效版本提出。     *)
(* 同一个 changeset 里的一对是互相符合的，跨 changeset 的搭配不符合。        *)
(*                                                                         *)
(* AtomicFlip = TRUE   两个指针在一个存储事务里一起翻。                      *)
(* AtomicFlip = FALSE  先翻 covenant 指针，再翻 schema 指针。                *)
(* CheckBase  = TRUE   激活时核对 changeset 所基于的版本仍是生效版本。       *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Changeset, AtomicFlip, CheckBase

ASSUME AtomicFlip \in BOOLEAN
ASSUME CheckBase \in BOOLEAN

VARIABLES
    activeCov,  \* 生效 covenant 来自哪个 changeset，"genesis" 表示初始
    activeSch,  \* 生效 schema 来自哪个 changeset
    version,    \* 生效版本号
    base,       \* 每个 changeset 提出时所基于的版本
    status,     \* 每个 changeset 的状态
    seen,       \* 每个 changeset 激活那一刻的生效版本
    half        \* 非原子翻转时，已翻了 covenant 还没翻 schema 的 changeset

vars == <<activeCov, activeSch, version, base, status, seen, half>>

Init ==
    /\ activeCov = "genesis"
    /\ activeSch = "genesis"
    /\ version = 0
    /\ base = [c \in Changeset |-> 0]
    /\ status = [c \in Changeset |-> "open"]
    /\ seen = [c \in Changeset |-> 0]
    /\ half = "none"

Fresh(c) == ~CheckBase \/ base[c] = version

ActivateAtomic(c) ==
    /\ AtomicFlip /\ status[c] = "open" /\ Fresh(c)
    /\ activeCov' = c
    /\ activeSch' = c
    /\ version' = version + 1
    /\ status' = [status EXCEPT ![c] = "committed"]
    /\ seen' = [seen EXCEPT ![c] = version]
    /\ UNCHANGED <<base, half>>

FlipCovenant(c) ==
    /\ ~AtomicFlip /\ status[c] = "open" /\ Fresh(c)
    /\ activeCov' = c
    /\ status' = [status EXCEPT ![c] = "flipping"]
    /\ half' = c
    /\ seen' = [seen EXCEPT ![c] = version]
    /\ UNCHANGED <<activeSch, version, base>>

FlipSchema(c) ==
    /\ ~AtomicFlip /\ status[c] = "flipping"
    /\ activeSch' = c
    /\ version' = version + 1
    /\ status' = [status EXCEPT ![c] = "committed"]
    /\ half' = IF half = c THEN "none" ELSE half
    /\ UNCHANGED <<activeCov, base, seen>>

(* 基于旧版本的 changeset 被拒，它不改变生效定义。 *)
RejectStale(c) ==
    /\ CheckBase /\ status[c] = "open" /\ base[c] # version
    /\ status' = [status EXCEPT ![c] = "rejected"]
    /\ UNCHANGED <<activeCov, activeSch, version, base, seen, half>>

(* 被拒之后，调用方基于新的生效版本重新提出。 *)
Rebase(c) ==
    /\ status[c] = "rejected"
    /\ base' = [base EXCEPT ![c] = version]
    /\ status' = [status EXCEPT ![c] = "open"]
    /\ UNCHANGED <<activeCov, activeSch, version, seen, half>>

Next ==
    \E c \in Changeset :
        \/ ActivateAtomic(c)
        \/ FlipCovenant(c)
        \/ FlipSchema(c)
        \/ RejectStale(c)
        \/ Rebase(c)

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ \A c \in Changeset :
        /\ WF_vars(ActivateAtomic(c))
        /\ WF_vars(RejectStale(c))
        /\ WF_vars(Rebase(c))

-----------------------------------------------------------------------------

(* 生效的一对来自同一个 changeset，所以互相符合。 *)
ActiveConformant == activeCov = activeSch

(* 过期的激活不顶替生效定义：每个已激活的 changeset，激活时的生效版本就是它所基于的版本。 *)
NoStaleDisplacement ==
    \A c \in Changeset : status[c] = "committed" => base[c] = seen[c]

(* 重试收敛：每个 changeset 最终都被激活。 *)
AllEventuallyCommitted == \A c \in Changeset : <>(status[c] = "committed")

=============================================================================
