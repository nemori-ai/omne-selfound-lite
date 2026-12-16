------------------------------- MODULE Reclaim -------------------------------
(***************************************************************************)
(* 回收：用一份基线替代日志的一段前缀。守 I-4、I-53。                       *)
(*                                                                         *)
(* 一个租户的日志前缀（位置 1 到 P）要被一份基线替代。回收分三步：          *)
(* 写基线，追加回收记录，删旧前缀。进程可以在任意两步之间崩溃；              *)
(* 没有落盘的基线随崩溃丢失。重启时没有回收记录的基线被丢掉。                *)
(* 另有一个备份在读同一段前缀。                                             *)
(*                                                                         *)
(* Order = "baseline_record_delete"  先写基线，再追加记录，最后删前缀。      *)
(* Order = "record_baseline_delete"  先追加记录，再写基线。                  *)
(* Order = "baseline_delete_record"  先删前缀，再追加记录。                  *)
(* Durable = TRUE   追加记录之前基线已经落盘。                              *)
(* Durable = FALSE  基线写出去就算数，落盘在之后的某个时刻。                 *)
(* Hold = TRUE      有备份在读前缀时不删。                                  *)
(* Hold = FALSE     删前缀不看备份。                                        *)
(*                                                                         *)
(* 读者的规则：有回收记录就从基线折叠，没有就从前缀折叠。                    *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS Order, Durable, Hold, MaxCrash

ASSUME Order \in {"baseline_record_delete", "record_baseline_delete", "baseline_delete_record"}
ASSUME Durable \in BOOLEAN /\ Hold \in BOOLEAN /\ MaxCrash \in Nat

VARIABLES
    baseline,   \* "none"、"volatile"（写了没落盘）、"durable"
    record,     \* 回收记录是否在日志里
    prefix,     \* 旧前缀："whole"、"partial"（删了一部分）、"gone"
    up,         \* 回收进程是否活着
    crashes,    \* 已经崩溃的次数
    backup,     \* 备份："idle"、"prefix"（正在读前缀）、"baseline"（正在读基线）、"done"
    copied      \* 备份拷到的："none"、"whole"、"broken"

vars == <<baseline, record, prefix, up, crashes, backup, copied>>

Init ==
    /\ baseline = "none"
    /\ record = FALSE
    /\ prefix = "whole"
    /\ up = TRUE
    /\ crashes = 0
    /\ backup = "idle"
    /\ copied = "none"

(* 写基线要读完整的前缀。 *)
WriteBaseline ==
    /\ up /\ baseline = "none" /\ prefix = "whole"
    /\ Order = "record_baseline_delete" => record
    /\ baseline' = IF Durable THEN "durable" ELSE "volatile"
    /\ UNCHANGED <<record, prefix, up, crashes, backup, copied>>

(* 没有先等落盘的基线，在之后的某个时刻落盘。 *)
Flush ==
    /\ up /\ baseline = "volatile"
    /\ baseline' = "durable"
    /\ UNCHANGED <<record, prefix, up, crashes, backup, copied>>

AppendRecord ==
    /\ up /\ ~record
    /\ Order = "baseline_record_delete" => baseline # "none"
    /\ Order = "baseline_delete_record" => prefix = "gone"
    /\ record' = TRUE
    /\ UNCHANGED <<baseline, prefix, up, crashes, backup, copied>>

(* 删前缀分两步，中间可以崩溃。删除可以在重启后补做。 *)
DeleteStep ==
    /\ up /\ prefix # "gone" /\ baseline # "none"
    /\ Order # "baseline_delete_record" => record
    /\ Hold => backup # "prefix"
    /\ prefix' = IF prefix = "whole" THEN "partial" ELSE "gone"
    /\ UNCHANGED <<baseline, record, up, crashes, backup, copied>>

Crash ==
    /\ up /\ crashes < MaxCrash
    /\ up' = FALSE
    /\ crashes' = crashes + 1
    /\ baseline' = IF baseline = "volatile" THEN "none" ELSE baseline
    /\ UNCHANGED <<record, prefix, backup, copied>>

(* 重启：没有回收记录指着的基线是孤儿，丢掉重做。 *)
Restart ==
    /\ ~up
    /\ up' = TRUE
    /\ baseline' = IF record THEN baseline ELSE "none"
    /\ UNCHANGED <<record, prefix, crashes, backup, copied>>

(* 备份按读者的规则选来源，读前缀时前缀必须完整。 *)
BackupStart ==
    /\ backup = "idle"
    /\ IF record /\ baseline = "durable"
         THEN backup' = "baseline"
         ELSE prefix = "whole" /\ backup' = "prefix"
    /\ UNCHANGED <<baseline, record, prefix, up, crashes, copied>>

BackupFinish ==
    /\ backup \in {"prefix", "baseline"}
    /\ copied' = IF backup = "prefix" /\ prefix # "whole" THEN "broken" ELSE "whole"
    /\ backup' = "done"
    /\ UNCHANGED <<baseline, record, prefix, up, crashes>>

Progress == WriteBaseline \/ Flush \/ AppendRecord \/ DeleteStep \/ Restart \/ BackupFinish

Next == Progress \/ Crash \/ BackupStart

Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

-----------------------------------------------------------------------------

TypeOK ==
    /\ baseline \in {"none", "volatile", "durable"}
    /\ record \in BOOLEAN
    /\ prefix \in {"whole", "partial", "gone"}
    /\ up \in BOOLEAN
    /\ crashes \in 0..MaxCrash
    /\ backup \in {"idle", "prefix", "baseline", "done"}
    /\ copied \in {"none", "whole", "broken"}

(* 任何时刻读者都有一个完整并且崩溃后还在的来源。 *)
SourceAlways ==
    \/ ~record /\ prefix = "whole"
    \/ record /\ baseline = "durable"

(* 备份拷到的要么是完整的前缀，要么是基线。 *)
BackupWhole == copied # "broken"

(* 崩溃有限次之后，回收做完并停在做完的状态。 *)
Finishes == <>[](record /\ baseline = "durable" /\ prefix = "gone")

=============================================================================
