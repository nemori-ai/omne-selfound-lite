/-
I-2 准入是全函数；I-3 原子可见；I-7 每个已提交状态满足生效的约束。
公理 P2：裁决是（状态，事务）的纯函数。
-/
namespace Omne.Transaction

variable {S T : Type}

/-- 提交。只有应用成功且新状态合规时才换成新状态，否则留在原状态。 -/
def commit (apply : S → T → Option S) (ok : S → Bool) (s : S) (tx : T) : S :=
  match apply s tx with
  | some s' => if ok s' then s' else s
  | none => s

def runLog (apply : S → T → Option S) (ok : S → Bool) (s : S) (txs : List T) : S :=
  txs.foldl (commit apply ok) s

/-- T-TX-1 提交保持合规。 -/
theorem commit_keeps_ok (apply : S → T → Option S) (ok : S → Bool) (s : S) (tx : T)
    (h : ok s = true) : ok (commit apply ok s tx) = true := by
  unfold commit
  split
  · split <;> simp_all
  · exact h

/-- T-TX-2 任意长的事务序列之后，当前状态仍合规。 -/
theorem log_keeps_ok (apply : S → T → Option S) (ok : S → Bool) (s : S) (txs : List T)
    (h : ok s = true) : ok (runLog apply ok s txs) = true := by
  unfold runLog
  induction txs generalizing s with
  | nil => exact h
  | cons tx txs ih => exact ih _ (commit_keeps_ok apply ok s tx h)

/-- T-TX-3 全有或全无。提交的结果要么是原状态，要么是事务完整应用的结果。 -/
theorem commit_all_or_nothing (apply : S → T → Option S) (ok : S → Bool) (s : S) (tx : T) :
    commit apply ok s tx = s ∨ apply s tx = some (commit apply ok s tx) := by
  unfold commit
  split
  · split <;> simp_all
  · exact Or.inl rfl

/-- T-TX-4 被拒的事务不留痕迹。把它从序列里去掉，结果不变。 -/
theorem rejected_leaves_no_trace (apply : S → T → Option S) (ok : S → Bool) (s : S) (tx : T)
    (rest : List T) (h : commit apply ok s tx = s) :
    runLog apply ok s (tx :: rest) = runLog apply ok s rest := by
  simp only [runLog, List.foldl_cons, h]

/-- 先换状态再判合规的提交。 -/
def commitUnchecked (apply : S → T → Option S) (s : S) (tx : T) : S :=
  match apply s tx with
  | some s' => s'
  | none => s

/-- T-TX-5 反例。不判合规的提交会把不合规的状态变成当前状态。 -/
theorem unchecked_breaks :
    ∃ (apply : Nat → Nat → Option Nat) (ok : Nat → Bool) (s tx : Nat),
      ok s = true ∧ ok (commitUnchecked apply s tx) = false := by
  exact ⟨fun _ _ => some 1, fun s => s == 0, 0, 0, by decide⟩

end Omne.Transaction
