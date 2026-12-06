/-
I-19 时间正交，历史只增。公理 P8：事务时间上的记录只追加。
-/
namespace Omne.Temporal

variable {A : Type}

/-- 一条双时态记录。`tx` 是系统得知的时刻；有效区间是左闭右开的 [validFrom, validTo)。 -/
structure Rec (A : Type) where
  tx : Nat
  validFrom : Nat
  validTo : Nat
  payload : A

/-- 系统在时刻 t 已经知道的记录。 -/
def knownAt (t : Nat) (h : List (Rec A)) : List (Rec A) :=
  h.filter (fun r => decide (r.tx ≤ t))

/-- 在世界时刻 v 成立的记录。 -/
def validAt (v : Nat) (h : List (Rec A)) : List (Rec A) :=
  h.filter (fun r => decide (r.validFrom ≤ v ∧ v < r.validTo))

/-- as-of 读：站在系统时刻 t，看世界时刻 v。 -/
def asOf (t v : Nat) (h : List (Rec A)) : List (Rec A) :=
  validAt v (knownAt t h)

/-- T-TEMP-1 as-of 稳定。只追加事务时间更晚的记录，不改变过去时刻的 as-of 读。 -/
theorem asOf_stable (t v : Nat) (h new : List (Rec A)) (hnew : ∀ r, r ∈ new → t < r.tx) :
    asOf t v (h ++ new) = asOf t v h := by
  have hnil : knownAt t new = [] := by
    unfold knownAt
    rw [List.filter_eq_nil_iff]
    intro r hr
    have := hnew r hr
    simp only [decide_eq_true_eq]
    omega
  simp only [asOf, knownAt, List.filter_append] at hnil ⊢
  rw [hnil, List.append_nil]

/-- T-TEMP-2 两条时间轴正交。两个过滤可交换。 -/
theorem axes_commute (t v : Nat) (h : List (Rec A)) :
    validAt v (knownAt t h) = knownAt t (validAt v h) := by
  simp only [validAt, knownAt, List.filter_filter, Bool.and_comm]

/-- T-TEMP-3 知识随事务时间单调增加。 -/
theorem known_monotone (t t' : Nat) (h : List (Rec A)) (hle : t ≤ t') (r : Rec A)
    (hr : r ∈ knownAt t h) : r ∈ knownAt t' h := by
  simp only [knownAt, List.mem_filter, decide_eq_true_eq] at hr ⊢
  exact ⟨hr.1, Nat.le_trans hr.2 hle⟩

/-- T-TEMP-4 迟到的修正。存在一条迟到的记录，它改变「现在对过去的看法」，
不改变「过去对过去的看法」。 -/
theorem late_correction :
    ∃ (h new : List (Rec Nat)) (t t' v : Nat),
      t < t' ∧ asOf t v (h ++ new) = asOf t v h ∧ asOf t' v (h ++ new) ≠ asOf t' v h := by
  refine ⟨[], [⟨5, 0, 10, 0⟩], 0, 5, 0, by decide, ?_, ?_⟩
  · simp [asOf, knownAt, validAt]
  · simp [asOf, knownAt, validAt]

/-- 原地覆盖：把第 i 条换成新记录。 -/
def overwrite (h : List (Rec A)) (i : Nat) (r : Rec A) : List (Rec A) :=
  h.set i r

/-- T-TEMP-5 反例。原地覆盖破坏 as-of 稳定。 -/
theorem overwrite_breaks :
    ∃ (h : List (Rec Nat)) (i : Nat) (r : Rec Nat) (t v : Nat),
      t < r.tx ∧ asOf t v (overwrite h i r) ≠ asOf t v h := by
  refine ⟨[⟨0, 0, 10, 0⟩], 0, ⟨5, 0, 10, 1⟩, 0, 0, by decide, ?_⟩
  simp [asOf, knownAt, validAt, overwrite]

end Omne.Temporal
