/-
I-34 策略即承诺；I-36 全链有前提。
值的历史、血缘、保留与按时间点读的声明检查。
-/
namespace Omne.Policy

inductive History where
  | latest
  | versioned
  | immutable
deriving DecidableEq, Repr

/-- 不可变拒绝覆盖；最新与版本允许覆盖。 -/
def overwriteAllowed : History → Bool
  | .latest => true
  | .versioned => true
  | .immutable => false

/-- T-POLICY-1 不可变上的覆盖被拒。 -/
theorem immutable_rejects_overwrite : overwriteAllowed .immutable = false := rfl

/-- T-POLICY-2 最新允许覆盖。 -/
theorem latest_allows_overwrite : overwriteAllowed .latest = true := rfl

/-- 源的历史是否至少是版本。 -/
def historyAtLeastVersioned : History → Bool
  | .latest => false
  | .versioned => true
  | .immutable => true

inductive Lineage where
  | none
  | audit
  | full
deriving DecidableEq, Repr

/-- 全链要求源的历史至少是版本；其余血缘不要求。 -/
def lineageAdmissible (l : Lineage) (h : History) : Bool :=
  match l with
  | .full => historyAtLeastVersioned h
  | _ => true

/-- T-POLICY-3 最新历史不能声明全链血缘。 -/
theorem full_needs_history : lineageAdmissible .full .latest = false := rfl

/-- T-POLICY-4 版本历史可以声明全链血缘。 -/
theorem full_with_version : lineageAdmissible .full .versioned = true := rfl

/-- T-POLICY-5 无血缘不要求历史。 -/
theorem no_lineage_any_history (h : History) : lineageAdmissible .none h = true := by
  cases h <;> rfl

structure Retention where
  ttl : Option Nat
  legalHold : Bool
  eraseOnRequest : Bool
deriving DecidableEq, Repr

/-- 法务保留阻止物理清除。 -/
def purgeAllowed (r : Retention) : Bool := !r.legalHold

/-- T-POLICY-6 法务保留期内清除被拒。 -/
theorem legal_hold_blocks_purge : purgeAllowed ⟨none, true, true⟩ = false := rfl

/-- T-POLICY-7 没有保留时清除允许。 -/
theorem no_hold_allows_purge : purgeAllowed ⟨none, false, true⟩ = true := rfl

/-- 按时间点读的窗口不能长于保留。 -/
def asOfWithin (window : Option Nat) (retention : Option Nat) : Bool :=
  match window, retention with
  | none, _ => true
  | some _, none => false
  | some w, some r => w ≤ r

/-- T-POLICY-8 没有保留时不能声明按时间点读。 -/
theorem asof_needs_retention : asOfWithin (some 10) none = false := rfl

/-- T-POLICY-9 窗口等于保留时允许。 -/
theorem asof_within_retention : asOfWithin (some 10) (some 10) = true := rfl

/-- T-POLICY-10 窗口超过保留时拒绝。 -/
theorem asof_beyond_retention : asOfWithin (some 11) (some 10) = false := by decide

end Omne.Policy
