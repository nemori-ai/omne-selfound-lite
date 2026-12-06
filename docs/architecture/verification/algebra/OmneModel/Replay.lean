/-
I-4 确定性重放。公理 P1：当前状态是已提交日志的折叠。
-/
namespace Omne.Replay

variable {S E : Type}

/-- 当前状态：从初始状态出发，按日志顺序折叠。 -/
def replay (step : S → E → S) (s₀ : S) (log : List E) : S :=
  log.foldl step s₀

/-- T-REPLAY-1 快照等价。先重放前缀得到快照，再从快照重放余下部分，等于从创世重放全部。 -/
theorem replay_append (step : S → E → S) (s₀ : S) (l₁ l₂ : List E) :
    replay step s₀ (l₁ ++ l₂) = replay step (replay step s₀ l₁) l₂ := by
  simp [replay, List.foldl_append]

/-- T-REPLAY-2 任意快照坐标。在第 n 条处切开重放，结果不变。 -/
theorem replay_split (step : S → E → S) (s₀ : S) (log : List E) (n : Nat) :
    replay step (replay step s₀ (log.take n)) (log.drop n) = replay step s₀ log := by
  rw [← replay_append, List.take_append_drop]

/-- T-REPLAY-3 缺口不可跳过。存在步函数与日志，跳过一条之后的结果与完整重放不同。 -/
theorem gap_changes_result :
    ∃ (step : Nat → Nat → Nat) (s₀ : Nat) (log : List Nat) (i : Nat),
      replay step s₀ (log.eraseIdx i) ≠ replay step s₀ log := by
  exact ⟨fun a b => a + b, 0, [1], 0, by decide⟩

/-- T-REPLAY-4 顺序不可交换。存在步函数与日志，交换两条之后的结果不同。 -/
theorem order_matters :
    ∃ (step : Nat → Nat → Nat) (s₀ : Nat) (a b : Nat),
      replay step s₀ [a, b] ≠ replay step s₀ [b, a] := by
  exact ⟨fun _ b => b, 0, 1, 2, by decide⟩

end Omne.Replay
