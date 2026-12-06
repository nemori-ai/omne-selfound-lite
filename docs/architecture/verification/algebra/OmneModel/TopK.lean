/-
I-15 候选复核与取前 k 的次序。
输入已按分数降序。p 是「对照图事实复核通过」。
-/
namespace Omne.TopK

variable {X : Type}

/-- 先复核再取前 k。 -/
def filterThenTake (p : X → Bool) (k : Nat) (xs : List X) : List X :=
  (xs.filter p).take k

/-- 先取前 k 再复核。 -/
def takeThenFilter (p : X → Bool) (k : Nat) (xs : List X) : List X :=
  (xs.take k).filter p

/-- T-TOPK-1 先复核再取，结果是满的：只要有 k 个合格的，就返回 k 个。 -/
theorem filterThenTake_full (p : X → Bool) (k : Nat) (xs : List X) :
    (filterThenTake p k xs).length = min k (xs.filter p).length := by
  simp only [filterThenTake, List.length_take]

/-- T-TOPK-2 先取再复核，结果不会更多。 -/
theorem takeThenFilter_le (p : X → Bool) (k : Nat) (xs : List X) :
    (takeThenFilter p k xs).length ≤ (filterThenTake p k xs).length := by
  simp only [takeThenFilter, filterThenTake, List.length_take]
  apply Nat.le_min.mpr
  constructor
  · exact Nat.le_trans (List.length_filter_le _ _) (List.length_take_le _ _)
  · exact ((List.take_sublist k xs).filter p).length_le

/-- T-TOPK-3 反例。先取再复核会少给：存在输入，使它返回的严格少于应有的。 -/
theorem takeThenFilter_short :
    ∃ (p : Nat → Bool) (k : Nat) (xs : List Nat),
      (takeThenFilter p k xs).length < (filterThenTake p k xs).length := by
  exact ⟨fun x => x == 1, 1, [0, 1], by decide⟩

/-- T-TOPK-4 补取循环的终点。窗口扩到覆盖全部候选时，两种次序的结果相同。 -/
theorem refill_converges (p : X → Bool) (k : Nat) (xs : List X) :
    (takeThenFilter p xs.length xs).take k = filterThenTake p k xs := by
  simp only [takeThenFilter, filterThenTake, List.take_length]

/-- T-TOPK-5 补取可以提前停。窗口 w 里已有 k 个合格的，就已经得到了正确结果。 -/
theorem refill_early_stop (p : X → Bool) (k w : Nat) (xs : List X)
    (h : k ≤ (takeThenFilter p w xs).length) :
    (takeThenFilter p w xs).take k = filterThenTake p k xs := by
  simp only [takeThenFilter] at h ⊢
  simp only [filterThenTake]
  conv => rhs; rw [← List.take_append_drop w xs, List.filter_append]
  rw [List.take_append_of_le_length h]

end Omne.TopK
