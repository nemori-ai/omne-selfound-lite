/-
I-17 有界观察。公理 P10：每层只向上一层暴露有界的摘要与可续取的句柄。
违反聚合的三条保证：计数守恒、不隐藏条目的存在、截断如实。
-/
namespace Omne.Aggregate

variable {K : Type} [DecidableEq K]

/-- 把一个键计入桶表。 -/
def bump (k : K) : List (K × Nat) → List (K × Nat)
  | [] => [(k, 1)]
  | (k', n) :: rest => if k' = k then (k', n + 1) :: rest else (k', n) :: bump k rest

/-- 聚合：按键分桶计数，桶的顺序是键首次出现的顺序。 -/
def aggregate (ks : List K) : List (K × Nat) :=
  ks.foldl (fun acc k => bump k acc) []

def total : List (K × Nat) → Nat
  | [] => 0
  | (_, n) :: rest => n + total rest

theorem total_bump (k : K) (acc : List (K × Nat)) : total (bump k acc) = total acc + 1 := by
  induction acc with
  | nil => rfl
  | cons p rest ih =>
    obtain ⟨k', n⟩ := p
    unfold bump
    split
    · simp only [total]; omega
    · simp only [total, ih]; omega

theorem bump_has (k : K) (acc : List (K × Nat)) : ∃ n, (k, n) ∈ bump k acc ∧ 0 < n := by
  induction acc with
  | nil => exact ⟨1, List.mem_cons_self, Nat.one_pos⟩
  | cons p rest ih =>
    obtain ⟨k', n⟩ := p
    unfold bump
    split
    · next hk => subst hk; exact ⟨n + 1, List.mem_cons_self, Nat.succ_pos _⟩
    · obtain ⟨m, hm, hpos⟩ := ih
      exact ⟨m, List.mem_cons_of_mem _ hm, hpos⟩

theorem bump_keeps (j k : K) (acc : List (K × Nat)) (n : Nat) (h : (k, n) ∈ acc) (hpos : 0 < n) :
    ∃ m, (k, m) ∈ bump j acc ∧ 0 < m := by
  induction acc with
  | nil => cases h
  | cons p rest ih =>
    obtain ⟨k', n'⟩ := p
    unfold bump
    split
    · rcases List.mem_cons.mp h with he | hr
      · simp only [Prod.mk.injEq] at he
        obtain ⟨rfl, rfl⟩ := he
        exact ⟨n + 1, List.mem_cons_self, Nat.succ_pos _⟩
      · exact ⟨n, List.mem_cons_of_mem _ hr, hpos⟩
    · rcases List.mem_cons.mp h with he | hr
      · exact ⟨n, he ▸ List.mem_cons_self, hpos⟩
      · obtain ⟨m, hm, hmpos⟩ := ih hr
        exact ⟨m, List.mem_cons_of_mem _ hm, hmpos⟩

theorem bump_mem (j k : K) (acc : List (K × Nat)) (n : Nat) (h : (k, n) ∈ bump j acc) :
    k = j ∨ ∃ m, (k, m) ∈ acc := by
  induction acc with
  | nil =>
    simp only [bump, List.mem_singleton, Prod.mk.injEq] at h
    exact Or.inl h.1
  | cons p rest ih =>
    obtain ⟨k', n'⟩ := p
    unfold bump at h
    split at h
    · rcases List.mem_cons.mp h with he | hr
      · simp only [Prod.mk.injEq] at he
        exact Or.inr ⟨n', he.1 ▸ List.mem_cons_self⟩
      · exact Or.inr ⟨n, List.mem_cons_of_mem _ hr⟩
    · rcases List.mem_cons.mp h with he | hr
      · exact Or.inr ⟨n, he ▸ List.mem_cons_self⟩
      · rcases ih hr with hk | ⟨m, hm⟩
        · exact Or.inl hk
        · exact Or.inr ⟨m, List.mem_cons_of_mem _ hm⟩

/-- T-AGG-1 计数守恒。各桶计数之和等于条目总数。 -/
theorem total_aggregate (ks : List K) : total (aggregate ks) = ks.length := by
  suffices hgen : ∀ acc, total (ks.foldl (fun acc k => bump k acc) acc) = total acc + ks.length by
    simpa [aggregate, total] using hgen []
  induction ks with
  | nil => intro acc; rfl
  | cons k ks ih =>
    intro acc
    simp only [List.foldl_cons, ih, total_bump, List.length_cons]
    omega

/-- T-AGG-2 不隐藏存在。每个出现过的键都有一个计数为正的桶。 -/
theorem key_present (ks : List K) (k : K) (h : k ∈ ks) :
    ∃ n, (k, n) ∈ aggregate ks ∧ 0 < n := by
  suffices hgen : ∀ acc, (k ∈ ks ∨ ∃ n, (k, n) ∈ acc ∧ 0 < n) →
      ∃ n, (k, n) ∈ ks.foldl (fun acc k => bump k acc) acc ∧ 0 < n from
    hgen [] (Or.inl h)
  clear h
  induction ks with
  | nil =>
    intro acc hacc
    rcases hacc with hm | hex
    · cases hm
    · exact hex
  | cons j ks ih =>
    intro acc hacc
    apply ih
    rcases hacc with hm | ⟨n, hn, hpos⟩
    · rcases List.mem_cons.mp hm with hkj | hks
      · subst hkj; exact Or.inr (bump_has k acc)
      · exact Or.inl hks
    · exact Or.inr (bump_keeps j k acc n hn hpos)

/-- T-AGG-3 不捏造。每个桶的键都确实出现过。 -/
theorem no_phantom (ks : List K) (k : K) (n : Nat) (h : (k, n) ∈ aggregate ks) : k ∈ ks := by
  suffices hgen : ∀ acc n, (k, n) ∈ ks.foldl (fun acc k => bump k acc) acc →
      k ∈ ks ∨ ∃ m, (k, m) ∈ acc by
    rcases hgen [] n h with hk | ⟨_, hm⟩
    · exact hk
    · cases hm
  clear h
  induction ks with
  | nil => intro acc n hm; exact Or.inr ⟨n, hm⟩
  | cons j ks ih =>
    intro acc n hm
    rcases ih (bump j acc) n hm with hk | ⟨m, hm'⟩
    · exact Or.inl (List.mem_cons_of_mem _ hk)
    · rcases bump_mem j k acc m hm' with hkj | hex
      · exact Or.inl (hkj ▸ List.mem_cons_self)
      · exact Or.inr hex

/-- 有界出口。 -/
structure Bounded (K : Type) where
  buckets : List (K × Nat)
  totalCount : Nat
  isPartial : Bool

/-- 只给前 limit 个桶，并报告总数与是否截断。 -/
def project (limit : Nat) (ks : List K) : Bounded K :=
  ⟨(aggregate ks).take limit, ks.length, decide (limit < (aggregate ks).length)⟩

/-- T-AGG-4 出口有界。 -/
theorem project_bounded (limit : Nat) (ks : List K) :
    (project limit ks).buckets.length ≤ limit := by
  exact List.length_take_le _ _

/-- T-AGG-5 截断如实。没有标截断时，给出的就是全部的桶。 -/
theorem project_honest (limit : Nat) (ks : List K) (h : (project limit ks).isPartial = false) :
    (project limit ks).buckets = aggregate ks := by
  simp only [project, decide_eq_false_iff_not, Nat.not_lt] at h ⊢
  exact List.take_of_length_le h

/-- T-AGG-6 截断时总数仍然如实。 -/
theorem project_total (limit : Nat) (ks : List K) :
    (project limit ks).totalCount = ks.length := by
  rfl

/-- 静默截断的出口：只给前 limit 个桶，不报告是否截断，也不报告总数。 -/
def projectSilent (limit : Nat) (ks : List K) : List (K × Nat) :=
  (aggregate ks).take limit

/-- T-AGG-7 反例。静默截断时，两份条目数不同的输入给出同样的出口，调用方分不出来。 -/
theorem silent_truncation_hides :
    ∃ (limit : Nat) (ks ks' : List Nat),
      ks.length ≠ ks'.length ∧ projectSilent limit ks = projectSilent limit ks' := by
  exact ⟨0, [], [1], by decide, rfl⟩

end Omne.Aggregate
