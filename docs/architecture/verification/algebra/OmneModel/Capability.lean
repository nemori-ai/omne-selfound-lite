/-
I-30 能力覆盖如实；I-31 权威唯一，派生可换。
公理 P11：一条访问路径可服务，当且仅当它需要的每种能力被搭配覆盖；每个租户恰有一个日志角色。
搭配是后端的有序列表。同一种能力有多个后端提供时取第一个。
-/
import OmneModel.Projection

namespace Omne.Capability

variable {B C : Type} [DecidableEq C]

/-- 后端 b 是否声明提供能力 c。 -/
def offers (provides : B → List C) (c : C) (b : B) : Bool :=
  (provides b).contains c

/-- 搭配 bs 是否覆盖能力 c。 -/
def covered (provides : B → List C) (bs : List B) (c : C) : Bool :=
  bs.any (offers provides c)

/-- 缺口：需要但没有后端提供的能力，次序同需要的次序。 -/
def missing (provides : B → List C) (bs : List B) (need : List C) : List C :=
  need.filter (fun c => !covered provides bs c)

/-- 可服务：没有缺口。 -/
def servable (provides : B → List C) (bs : List B) (need : List C) : Bool :=
  (missing provides bs need).isEmpty

/-- 指派：搭配里第一个提供该能力的后端。 -/
def assign (provides : B → List C) (bs : List B) (c : C) : Option B :=
  bs.find? (offers provides c)

/-- T-CAP-1 覆盖的含义。被覆盖当且仅当搭配里有后端声明提供它。 -/
theorem covered_iff (provides : B → List C) (bs : List B) (c : C) :
    covered provides bs c = true ↔ ∃ b, b ∈ bs ∧ c ∈ provides b := by
  simp [covered, offers]

/-- T-CAP-2 缺口具名且完整。缺口里恰是需要而未被覆盖的能力。 -/
theorem missing_exact (provides : B → List C) (bs : List B) (need : List C) (c : C) :
    c ∈ missing provides bs need ↔ c ∈ need ∧ covered provides bs c = false := by
  simp [missing]

/-- T-CAP-3 可服务当且仅当每种需要的能力都被覆盖。 -/
theorem servable_iff (provides : B → List C) (bs : List B) (need : List C) :
    servable provides bs need = true ↔ ∀ c, c ∈ need → covered provides bs c = true := by
  simp [servable, missing, List.filter_eq_nil_iff]

/-- T-CAP-4 不可服务时必能指出一个缺口。 -/
theorem unservable_names_gap (provides : B → List C) (bs : List B) (need : List C)
    (h : servable provides bs need = false) : ∃ c, c ∈ missing provides bs need := by
  unfold servable at h
  cases hm : missing provides bs need with
  | nil => simp [hm] at h
  | cons c rest => exact ⟨c, List.mem_cons_self⟩

/-- T-CAP-5 加后端单调。原来被覆盖的能力，在加了后端的搭配里仍被覆盖。 -/
theorem add_backend_keeps_covered (provides : B → List C) (bs extra : List B) (c : C)
    (h : covered provides bs c = true) : covered provides (bs ++ extra) c = true := by
  simp only [covered, List.any_append, Bool.or_eq_true]
  exact Or.inl h

/-- T-CAP-6 加后端不使可服务的路径变得不可服务。 -/
theorem add_backend_keeps_servable (provides : B → List C) (bs extra : List B) (need : List C)
    (h : servable provides bs need = true) : servable provides (bs ++ extra) need = true := by
  rw [servable_iff] at h ⊢
  intro c hc
  exact add_backend_keeps_covered provides bs extra c (h c hc)

/-- T-CAP-7 指派健全。被指派的后端在搭配里，并且声明提供这种能力。 -/
theorem assign_sound (provides : B → List C) (bs : List B) (c : C) (b : B)
    (h : assign provides bs c = some b) : b ∈ bs ∧ c ∈ provides b := by
  unfold assign at h
  refine ⟨List.mem_of_find?_eq_some h, ?_⟩
  have := List.find?_some h
  simpa [offers] using this

/-- T-CAP-8 指派完全。被覆盖的能力一定有后端被指派。 -/
theorem assign_total (provides : B → List C) (bs : List B) (c : C)
    (h : covered provides bs c = true) : (assign provides bs c).isSome = true := by
  unfold covered at h
  unfold assign
  rw [List.find?_isSome]
  simpa [List.any_eq_true] using h

/-- T-CAP-9 计划稳定。在搭配末尾加后端，不改变已被覆盖的能力的指派。 -/
theorem add_backend_keeps_plan (provides : B → List C) (bs extra : List B) (c : C)
    (h : covered provides bs c = true) :
    assign provides (bs ++ extra) c = assign provides bs c := by
  have hs := assign_total provides bs c h
  unfold assign at hs ⊢
  rw [List.find?_append]
  cases hf : bs.find? (offers provides c) with
  | none => simp [hf] at hs
  | some b => rfl

/-- T-CAP-10 反例。去掉后端可以让原来可服务的路径变得不可服务。 -/
theorem remove_backend_can_break :
    ∃ (provides : Nat → List Nat) (bs : List Nat) (need : List Nat),
      servable provides bs need = true ∧ servable provides [] need = false := by
  exact ⟨fun b => [b], [0], [0], by decide⟩

/-- 搭配里担任日志角色的后端。 -/
def logs (isLog : B → Bool) (bs : List B) : List B :=
  bs.filter isLog

/-- T-CAP-11 权威唯一。恰有一个日志角色时，搭配里担任日志的后端只有它。 -/
theorem unique_authority (isLog : B → Bool) (bs : List B)
    (h : (logs isLog bs).length = 1) :
    ∃ a, a ∈ bs ∧ isLog a = true ∧ ∀ b, b ∈ bs → isLog b = true → b = a := by
  obtain ⟨a, ha⟩ := List.length_eq_one_iff.mp h
  have hmem : a ∈ logs isLog bs := by rw [ha]; exact List.mem_singleton.mpr rfl
  unfold logs at hmem ha
  obtain ⟨hab, hal⟩ := List.mem_filter.mp hmem
  refine ⟨a, hab, hal, ?_⟩
  intro b hb hbl
  have : b ∈ bs.filter isLog := List.mem_filter.mpr ⟨hb, hbl⟩
  rw [ha] at this
  exact List.mem_singleton.mp this

/-- T-CAP-12 反例。两个日志角色时没有唯一权威。 -/
theorem two_logs_ambiguous :
    ∃ (isLog : Nat → Bool) (bs : List Nat),
      (logs isLog bs).length = 2 ∧ ¬ ∃ a, ∀ b, b ∈ bs → isLog b = true → b = a := by
  refine ⟨fun _ => true, [0, 1], by decide, ?_⟩
  rintro ⟨a, ha⟩
  have h0 := ha 0 (by simp) rfl
  have h1 := ha 1 (by simp) rfl
  omega

open Omne.Projection in
/-- T-CAP-13 重建一致。两个后端各自持有同一条日志的旁路视图，水位相同则内容相同。
换后端之后由日志重建，得到的就是原来那个视图。 -/
theorem rebuild_agrees {V E : Type} (f : V → E → V) (init : V) (log : List E)
    (v₁ v₂ : View V) (h₁ : Consistent f init log v₁) (h₂ : Consistent f init log v₂)
    (hw : v₁.wm = v₂.wm) : v₁.val = v₂.val := by
  rw [h₁.2, h₂.2, hw]

end Omne.Capability
