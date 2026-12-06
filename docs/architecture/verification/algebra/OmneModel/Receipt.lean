/-
I-5 稳定重放回执。公理 P3：执行与指纹观察的是同一个语义请求。
-/
namespace Omne.Receipt

variable {S K F R Q : Type} [DecidableEq K] [DecidableEq F]

inductive Outcome (R : Type) where
  | applied (r : R)
  | replayed (r : R)
  | conflict

/-- 系统：当前状态，加按操作标识记下的（指纹，回执）。 -/
structure Sys (S K F R : Type) where
  state : S
  receipts : K → Option (F × R)

/-- 提交。标识没见过就执行并记回执；见过且指纹相同就返回原回执；见过但指纹不同就报冲突。 -/
def submit (exec : S → Q → S × R) (fp : Q → F) (sys : Sys S K F R) (k : K) (q : Q) :
    Sys S K F R × Outcome R :=
  match sys.receipts k with
  | some (f, r) => if f = fp q then (sys, .replayed r) else (sys, .conflict)
  | none =>
    ({ state := (exec sys.state q).1,
       receipts := fun k' => if k' = k then some (fp q, (exec sys.state q).2) else sys.receipts k' },
     .applied (exec sys.state q).2)

/-- T-RECEIPT-1 重放返回原回执，且系统不再变化。 -/
theorem replay_returns_original (exec : S → Q → S × R) (fp : Q → F) (sys : Sys S K F R)
    (k : K) (q : Q) (h : sys.receipts k = none) :
    submit exec fp (submit exec fp sys k q).1 k q =
      ((submit exec fp sys k q).1, .replayed (exec sys.state q).2) := by
  simp [submit, h]

/-- T-RECEIPT-2 同标识不同内容报冲突，且系统不变。 -/
theorem conflict_no_effect (exec : S → Q → S × R) (fp : Q → F) (sys : Sys S K F R)
    (k : K) (q q' : Q) (h : sys.receipts k = none) (hne : fp q ≠ fp q') :
    submit exec fp (submit exec fp sys k q).1 k q' =
      ((submit exec fp sys k q).1, .conflict) := by
  simp [submit, h, hne]

/-- T-RECEIPT-3 至多一次生效。同一标识后续的任意多次提交都不再改变状态。 -/
theorem at_most_once (exec : S → Q → S × R) (fp : Q → F) (sys : Sys S K F R)
    (k : K) (q : Q) (qs : List Q) (h : sys.receipts k = none) :
    (qs.foldl (fun acc q' => (submit exec fp acc k q').1) (submit exec fp sys k q).1).state =
      (exec sys.state q).1 := by
  have hk : (submit exec fp sys k q).1.receipts k = some (fp q, (exec sys.state q).2) := by
    simp [submit, h]
  have hs : (submit exec fp sys k q).1.state = (exec sys.state q).1 := by
    simp [submit, h]
  suffices hgen : ∀ (acc : Sys S K F R) (r : F × R), acc.receipts k = some r →
      (qs.foldl (fun acc q' => (submit exec fp acc k q').1) acc) = acc by
    rw [hgen _ _ hk, hs]
  induction qs with
  | nil => intro acc r _; rfl
  | cons q' qs ih =>
    intro acc r hr
    have hsame : (submit exec fp acc k q').1 = acc := by
      obtain ⟨f, x⟩ := r
      simp only [submit, hr]
      split <;> rfl
    simp only [List.foldl_cons, hsame]
    exact ih acc r hr

/-- T-RECEIPT-4 别的标识的回执不受影响。 -/
theorem other_keys_untouched (exec : S → Q → S × R) (fp : Q → F) (sys : Sys S K F R)
    (k k' : K) (q : Q) (hne : k' ≠ k) :
    (submit exec fp sys k q).1.receipts k' = sys.receipts k' := by
  unfold submit
  cases sys.receipts k with
  | some p =>
    obtain ⟨f, r⟩ := p
    simp only
    split <;> rfl
  | none => simp [hne]

/-- 不记回执的提交：每次都执行。 -/
def submitNaive (exec : S → Q → S × R) (s : S) (q : Q) : S := (exec s q).1

/-- T-RECEIPT-5 反例。不记回执时，重试会二次生效。 -/
theorem naive_double_applies :
    ∃ (exec : Nat → Nat → Nat × Nat) (s q : Nat),
      submitNaive exec (submitNaive exec s q) q ≠ submitNaive exec s q := by
  exact ⟨fun s _ => (s + 1, 0), 0, 0, by decide⟩

end Omne.Receipt
