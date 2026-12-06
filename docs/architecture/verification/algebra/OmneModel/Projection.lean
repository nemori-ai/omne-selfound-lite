/-
I-13 图是唯一事实源；I-14 就绪如实；I-24 重复投递下恰好一次生效。
公理 P7：每个旁路视图是某个日志前缀的函数。
-/
namespace Omne.Projection

variable {V E : Type}

/-- 旁路视图：水位（已应用的日志条数）与派生值。 -/
structure View (V : Type) where
  wm : Nat
  val : V

/-- 投递日志第 i 条（从 0 计）。只有恰好等于水位的那一条被应用，其余是空操作。 -/
def deliver (f : V → E → V) (log : List E) (v : View V) (i : Nat) : View V :=
  match log[i]? with
  | some e => if i = v.wm then ⟨v.wm + 1, f v.val e⟩ else v
  | none => v

/-- 一串投递。序列可以重复、乱序、缺失、越界。 -/
def run (f : V → E → V) (log : List E) (v : View V) (ds : List Nat) : View V :=
  ds.foldl (deliver f log) v

/-- 视图与日志的某个前缀一致。 -/
def Consistent (f : V → E → V) (init : V) (log : List E) (v : View V) : Prop :=
  v.wm ≤ log.length ∧ v.val = (log.take v.wm).foldl f init

/-- T-PROJ-1 单步保持前缀一致。 -/
theorem deliver_consistent (f : V → E → V) (init : V) (log : List E) (v : View V) (i : Nat)
    (h : Consistent f init log v) : Consistent f init log (deliver f log v i) := by
  obtain ⟨hle, hval⟩ := h
  unfold deliver
  cases he : log[i]? with
  | none => exact ⟨hle, hval⟩
  | some e =>
    simp only
    split
    · next hi =>
      subst hi
      have hlt : v.wm < log.length := by
        rcases List.getElem?_eq_some_iff.mp he with ⟨hlt, _⟩; exact hlt
      refine ⟨hlt, ?_⟩
      simp only [hval, List.take_add_one, he, Option.toList_some, List.foldl_append,
        List.foldl_cons, List.foldl_nil]
    · exact ⟨hle, hval⟩

/-- T-PROJ-2 前缀一致。任意投递序列之后，视图恒等于日志某个前缀的折叠。 -/
theorem prefix_consistent (f : V → E → V) (init : V) (log : List E) (ds : List Nat) :
    Consistent f init log (run f log ⟨0, init⟩ ds) := by
  suffices hgen : ∀ v, Consistent f init log v → Consistent f init log (run f log v ds) from
    hgen _ ⟨Nat.zero_le _, by simp⟩
  induction ds with
  | nil => intro v hv; exact hv
  | cons d ds ih => intro v hv; exact ih _ (deliver_consistent f init log v d hv)

/-- T-PROJ-3 水位单调。 -/
theorem wm_monotone (f : V → E → V) (log : List E) (v : View V) (ds : List Nat) :
    v.wm ≤ (run f log v ds).wm := by
  induction ds generalizing v with
  | nil => exact Nat.le_refl _
  | cons d ds ih =>
    refine Nat.le_trans ?_ (ih (deliver f log v d))
    unfold deliver
    cases log[d]? with
    | none => exact Nat.le_refl _
    | some e =>
      simp only
      split
      · exact Nat.le_succ _
      · exact Nat.le_refl _

/-- T-PROJ-4 重复投递是空操作。 -/
theorem deliver_old_noop (f : V → E → V) (log : List E) (v : View V) (i : Nat)
    (h : i < v.wm) : deliver f log v i = v := by
  unfold deliver
  cases log[i]? with
  | none => rfl
  | some e =>
    simp only
    simp [Nat.ne_of_lt h]

/-- T-PROJ-5 重建等于增量。水位追平日志时，视图值等于整条日志的折叠，与投递历史无关。 -/
theorem rebuild_eq (f : V → E → V) (init : V) (log : List E) (ds : List Nat)
    (h : (run f log ⟨0, init⟩ ds).wm = log.length) :
    (run f log ⟨0, init⟩ ds).val = log.foldl f init := by
  have hc := prefix_consistent f init log ds
  rw [hc.2, h, List.take_length]

/-- T-PROJ-6 按序投递全部条目会追平日志。 -/
theorem in_order_complete (f : V → E → V) (init : V) (log : List E) :
    run f log ⟨0, init⟩ (List.range log.length) = ⟨log.length, log.foldl f init⟩ := by
  suffices hgen : ∀ k n, n + k = log.length →
      run f log ⟨n, (log.take n).foldl f init⟩ (List.range' n k) =
        ⟨log.length, log.foldl f init⟩ by
    have := hgen log.length 0 (Nat.zero_add _)
    simpa [List.range_eq_range'] using this
  intro k
  induction k with
  | zero =>
    intro n hn
    simp only [Nat.add_zero] at hn
    subst hn
    simp [run, List.take_length]
  | succ k ih =>
    intro n hn
    have hlt : n < log.length := by omega
    show run f log (deliver f log ⟨n, (log.take n).foldl f init⟩ n) (List.range' (n + 1) k) = _
    have hd : deliver f log ⟨n, (log.take n).foldl f init⟩ n =
        ⟨n + 1, (log.take (n + 1)).foldl f init⟩ := by
      unfold deliver
      rw [List.getElem?_eq_getElem hlt]
      simp only [ite_true]
      rw [List.take_add_one, List.getElem?_eq_getElem hlt, Option.toList_some,
        List.foldl_append, List.foldl_cons, List.foldl_nil]
    rw [hd]
    exact ih (n + 1) (by omega)

/-- T-PROJ-7 就绪门健全。水位不低于令牌 t 时，视图值包含前 t 条的全部效果。 -/
theorem gate_sound (f : V → E → V) (init : V) (log : List E) (ds : List Nat) (t : Nat)
    (h : t ≤ (run f log ⟨0, init⟩ ds).wm) :
    (run f log ⟨0, init⟩ ds).val =
      ((log.take (run f log ⟨0, init⟩ ds).wm).drop t).foldl f ((log.take t).foldl f init) := by
  have hc := prefix_consistent f init log ds
  rw [hc.2]
  conv => lhs; rw [← List.take_append_drop t (log.take (run f log ⟨0, init⟩ ds).wm)]
  rw [List.foldl_append, List.take_take, Nat.min_eq_left h]

/-- 不判水位的投递器：收到就应用。 -/
def deliverBlind (f : V → E → V) (log : List E) (v : View V) (i : Nat) : View V :=
  match log[i]? with
  | some e => ⟨v.wm + 1, f v.val e⟩
  | none => v

/-- T-PROJ-8 反例。不判水位的投递器在重复投递下破坏前缀一致。 -/
theorem blind_breaks :
    ∃ (log : List Nat) (ds : List Nat),
      ¬ Consistent (fun a e => a + e) 0 log
        (ds.foldl (deliverBlind (fun a e => a + e) log) ⟨0, 0⟩) := by
  refine ⟨[1], [0, 0], ?_⟩
  intro h
  exact absurd h.1 (by decide)

end Omne.Projection
