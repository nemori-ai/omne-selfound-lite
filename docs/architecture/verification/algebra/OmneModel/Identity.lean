/-
I-11 标识不复用，历史可解释。公理 P5：标识由单调计数器分配，墓碑永久。
-/
namespace Omne.Identity

variable {D : Type}

/-- 一份 schema 的字段表：活着的字段、墓碑、下一个可分配的标识。 -/
structure Schema (D : Type) where
  live : Nat → Option D
  dead : Nat → Bool
  next : Nat

/-- 合式：未分配的标识既不活也不死；墓碑不再活着。 -/
def WF (s : Schema D) : Prop :=
  (∀ i, s.next ≤ i → s.live i = none ∧ s.dead i = false) ∧
  (∀ i, s.dead i = true → s.live i = none)

inductive Op (D : Type) where
  | add (d : D)
  | alter (i : Nat) (d : D)
  | drop (i : Nat)

/-- 一步演化。对不存在的字段做 alter 或 drop 是空操作。 -/
def step (s : Schema D) : Op D → Schema D
  | .add d =>
    { live := fun i => if i = s.next then some d else s.live i,
      dead := s.dead,
      next := s.next + 1 }
  | .alter i d =>
    match s.live i with
    | some _ => { live := fun j => if j = i then some d else s.live j, dead := s.dead, next := s.next }
    | none => s
  | .drop i =>
    match s.live i with
    | some _ =>
      { live := fun j => if j = i then none else s.live j,
        dead := fun j => if j = i then true else s.dead j,
        next := s.next }
    | none => s

def run (s : Schema D) (ops : List (Op D)) : Schema D := ops.foldl step s

def empty : Schema D := ⟨fun _ => none, fun _ => false, 0⟩

/-- T-IDENT-1 空 schema 合式。 -/
theorem wf_empty : WF (empty : Schema D) := by
  exact ⟨fun _ _ => ⟨rfl, rfl⟩, fun _ h => Bool.noConfusion h⟩

/-- T-IDENT-2 一步演化保持合式。 -/
theorem wf_step (s : Schema D) (op : Op D) (h : WF s) : WF (step s op) := by
  obtain ⟨h1, h2⟩ := h
  cases op with
  | add d =>
    refine ⟨fun i hi => ?_, fun i hi => ?_⟩
    · simp only [step] at hi ⊢
      have hne : i ≠ s.next := by omega
      simp only [hne, ite_false]
      exact h1 i (by omega)
    · simp only [step] at hi ⊢
      by_cases hin : i = s.next
      · subst hin
        rw [(h1 s.next (Nat.le_refl _)).2] at hi
        exact Bool.noConfusion hi
      · simp only [hin, ite_false]
        exact h2 i hi
  | alter i d =>
    simp only [step]
    cases hl : s.live i with
    | none => exact ⟨h1, h2⟩
    | some x =>
      simp only
      refine ⟨fun j hj => ?_, fun j hj => ?_⟩
      · have hne : j ≠ i := by
          intro hji
          subst hji
          rw [(h1 j hj).1] at hl
          cases hl
        simp only [hne, ite_false]
        exact h1 j hj
      · have hne : j ≠ i := by
          intro hji
          subst hji
          rw [h2 j hj] at hl
          cases hl
        simp only [hne, ite_false]
        exact h2 j hj
  | drop i =>
    simp only [step]
    cases hl : s.live i with
    | none => exact ⟨h1, h2⟩
    | some x =>
      simp only
      refine ⟨fun j hj => ?_, fun j hj => ?_⟩
      · have hne : j ≠ i := by
          intro hji
          subst hji
          rw [(h1 j hj).1] at hl
          cases hl
        simp only [hne, ite_false]
        exact h1 j hj
      · by_cases hji : j = i
        · simp [hji]
        · simp only [hji, ite_false] at hj ⊢
          exact h2 j hj

/-- T-IDENT-3 任意演化序列保持合式。 -/
theorem wf_run (s : Schema D) (ops : List (Op D)) (h : WF s) : WF (run s ops) := by
  unfold run
  induction ops generalizing s with
  | nil => exact h
  | cons op ops ih => exact ih _ (wf_step s op h)

/-- T-IDENT-4 墓碑永久。 -/
theorem dead_forever (s : Schema D) (ops : List (Op D)) (i : Nat) (h : s.dead i = true) :
    (run s ops).dead i = true := by
  unfold run
  induction ops generalizing s with
  | nil => exact h
  | cons op ops ih =>
    apply ih
    cases op with
    | add d => exact h
    | alter j d =>
      simp only [step]
      cases s.live j with
      | none => exact h
      | some _ => exact h
    | drop j =>
      simp only [step]
      cases s.live j with
      | none => exact h
      | some _ =>
        simp only
        by_cases hji : i = j
        · simp [hji]
        · simp [hji, h]

/-- T-IDENT-5 标识不复用。成了墓碑的标识，此后任何演化都不会让它重新活过来。 -/
theorem never_reused (s : Schema D) (ops : List (Op D)) (i : Nat) (hwf : WF s)
    (h : s.dead i = true) : (run s ops).live i = none := by
  exact (wf_run s ops hwf).2 i (dead_forever s ops i h)

/-- T-IDENT-6 计数器单调。 -/
theorem next_monotone (s : Schema D) (ops : List (Op D)) : s.next ≤ (run s ops).next := by
  unfold run
  induction ops generalizing s with
  | nil => exact Nat.le_refl _
  | cons op ops ih =>
    refine Nat.le_trans ?_ (ih (step s op))
    cases op with
    | add d => exact Nat.le_succ _
    | alter j d =>
      simp only [step]
      cases s.live j with
      | none => exact Nat.le_refl _
      | some _ => exact Nat.le_refl _
    | drop j =>
      simp only [step]
      cases s.live j with
      | none => exact Nat.le_refl _
      | some _ => exact Nat.le_refl _

/-- T-IDENT-7 新分配的标识是新的。它此前既不活也不死。 -/
theorem add_is_fresh (s : Schema D) (hwf : WF s) :
    s.live s.next = none ∧ s.dead s.next = false := by
  exact hwf.1 s.next (Nat.le_refl _)

/-- T-IDENT-8 分配过的标识不回到「未分配」。它以后要么仍活着，要么是墓碑。 -/
theorem allocated_stays (s : Schema D) (ops : List (Op D)) (i : Nat)
    (h : (s.live i).isSome = true ∨ s.dead i = true) :
    ((run s ops).live i).isSome = true ∨ (run s ops).dead i = true := by
  unfold run
  induction ops generalizing s with
  | nil => exact h
  | cons op ops ih =>
    apply ih
    cases op with
    | add d =>
      simp only [step]
      by_cases hin : i = s.next
      · simp [hin]
      · simpa [hin] using h
    | alter j d =>
      simp only [step]
      cases hl : s.live j with
      | none => exact h
      | some _ =>
        simp only
        by_cases hij : i = j
        · simp [hij]
        · simpa [hij] using h
    | drop j =>
      simp only [step]
      cases hl : s.live j with
      | none => exact h
      | some _ =>
        simp only
        by_cases hij : i = j
        · simp [hij]
        · simpa [hij] using h

/-- 按名字寻址的字段表：删除后可以再加同名字段。 -/
def nameStep (s : List (String × Nat)) : String × Option Nat → List (String × Nat)
  | (n, some d) => (n, d) :: s.filter (fun p => p.1 ≠ n)
  | (n, none) => s.filter (fun p => p.1 ≠ n)

/-- T-IDENT-9 反例。按名字寻址时，删除再添加同名字段，旧记录里的名字就指向了新定义。 -/
theorem name_addressing_reuses :
    ∃ (s : List (String × Nat)) (n : String) (d d' : Nat),
      d ≠ d' ∧ (n, d) ∈ s ∧ (n, d') ∈ nameStep (nameStep s (n, none)) (n, some d') := by
  refine ⟨[("a", 1)], "a", 1, 2, by decide, List.mem_cons_self, ?_⟩
  simp [nameStep]

end Omne.Identity
