/-
I-20 派生有根。公理 P9：派生关系良基。
`derives x y` 读作「x 派生自 y」。`raw` 是原始证据。`eff` 是当前有效并满足激活策略。
-/
namespace Omne.Grounding

variable {N : Type}

/-- 有根：自己是有效的原始证据，或派生自一个有根的元素并且自己有效。 -/
inductive Grounded (derives : N → N → Prop) (raw eff : N → Prop) : N → Prop where
  | base {x : N} : raw x → eff x → Grounded derives raw eff x
  | step {x y : N} : derives x y → eff x → Grounded derives raw eff y →
      Grounded derives raw eff x

/-- T-GROUND-1 良基蕴含有根。派生关系良基、每个非原始元素至少有一个来源、全部元素有效时，
每个元素都有根。 -/
theorem grounded_of_wf (derives : N → N → Prop) (raw eff : N → Prop)
    (wf : WellFounded (fun y x => derives x y))
    (alleff : ∀ x, eff x)
    (total : ∀ x, ¬ raw x → ∃ y, derives x y) :
    ∀ x, Grounded derives raw eff x := by
  intro x
  induction x using wf.induction with
  | _ x ih =>
    by_cases hr : raw x
    · exact Grounded.base hr (alleff x)
    · obtain ⟨y, hy⟩ := total x hr
      exact Grounded.step hy (alleff x) (ih y hy)

/-- T-GROUND-2 对有效性单调。有效的元素越多，有根的元素越多。 -/
theorem grounded_mono (derives : N → N → Prop) (raw : N → Prop) {eff eff' : N → Prop}
    (h : ∀ x, eff x → eff' x) :
    ∀ x, Grounded derives raw eff x → Grounded derives raw eff' x := by
  intro x hx
  induction hx with
  | base hr he => exact Grounded.base hr (h _ he)
  | step hd he _ ih => exact Grounded.step hd (h _ he) ih

/-- T-GROUND-3 有根的元素自己有效。 -/
theorem grounded_eff (derives : N → N → Prop) (raw eff : N → Prop) (x : N)
    (h : Grounded derives raw eff x) : eff x := by
  cases h with
  | base _ he => exact he
  | step _ he _ => exact he

/-- T-GROUND-4 撤回非单调。存在一个图，撤掉一条证据的有效性之后，原先有根的元素不再有根。
所以撤回之后要重算受影响的下游，不能只改被撤回的那一条。 -/
theorem retraction_ungrounds :
    ∃ (derives : Bool → Bool → Prop) (raw eff eff' : Bool → Prop),
      (∀ x, eff' x → eff x) ∧
      Grounded derives raw eff true ∧ ¬ Grounded derives raw eff' true := by
  refine ⟨fun x y => x = true ∧ y = false, fun x => x = false, fun _ => True,
    fun x => x = true, fun _ _ => trivial, ?_, ?_⟩
  · exact Grounded.step ⟨rfl, rfl⟩ trivial (Grounded.base rfl trivial)
  · intro hg
    cases hg with
    | base hr _ => exact Bool.noConfusion hr
    | step hd _ hy =>
      obtain ⟨_, rfl⟩ := hd
      cases hy with
      | base _ he => exact Bool.noConfusion he
      | step hd' _ _ => exact Bool.noConfusion hd'.1

/-- T-GROUND-5 环不能自证。只在环上互相派生、够不到原始证据的元素没有根。 -/
theorem cycle_not_grounded :
    ∃ (derives : Bool → Bool → Prop) (raw eff : Bool → Prop),
      (∀ x, eff x) ∧ derives true false ∧ derives false true ∧
      ¬ Grounded derives raw eff true := by
  refine ⟨fun x y => x ≠ y, fun _ => False, fun _ => True, fun _ => trivial,
    Bool.noConfusion, Bool.noConfusion, ?_⟩
  have hnone : ∀ x, ¬ Grounded (fun x y : Bool => x ≠ y) (fun _ => False) (fun _ => True) x := by
    intro x hg
    induction hg with
    | base hr _ => exact hr
    | step _ _ _ ih => exact ih
  exact hnone true

/-- T-GROUND-6 「直接来源必须是原始证据」这条规则不完备。存在有根的元素，它自己不是原始证据，
它的直接来源里也没有原始证据。 -/
theorem depth_one_incomplete :
    ∃ (derives : Nat → Nat → Prop) (raw eff : Nat → Prop) (x : Nat),
      Grounded derives raw eff x ∧ ¬ (raw x ∨ ∃ y, derives x y ∧ raw y) := by
  refine ⟨fun x y => y = x + 1, fun x => x = 2, fun _ => True, 0, ?_, ?_⟩
  · exact Grounded.step rfl trivial (Grounded.step rfl trivial (Grounded.base rfl trivial))
  · intro h
    rcases h with h | ⟨y, hy, hr⟩
    · exact absurd h (by decide)
    · subst hy
      exact absurd hr (by decide)

/-- 深度一规则：自己有效，并且是原始证据或有一个有效的直接来源。 -/
def DepthOne (derives : N → N → Prop) (raw eff : N → Prop) (x : N) : Prop :=
  eff x ∧ (raw x ∨ ∃ y, derives x y ∧ eff y)

/-- T-GROUND-7 深度一规则是必要条件。有根的元素都通过它，所以它不会错拒。 -/
theorem depth_one_necessary (derives : N → N → Prop) (raw eff : N → Prop) (x : N)
    (h : Grounded derives raw eff x) : DepthOne derives raw eff x := by
  cases h with
  | base hr he => exact ⟨he, Or.inl hr⟩
  | step hd he hy => exact ⟨he, Or.inr ⟨_, hd, grounded_eff derives raw eff _ hy⟩⟩

/-- T-GROUND-8 深度一规则不是充分条件。互相派生的两个元素都通过它，却都没有根。 -/
theorem depth_one_not_sufficient :
    ∃ (derives : Bool → Bool → Prop) (raw eff : Bool → Prop),
      DepthOne derives raw eff true ∧ ¬ Grounded derives raw eff true := by
  refine ⟨fun x y => x ≠ y, fun _ => False, fun _ => True,
    ⟨trivial, Or.inr ⟨false, by decide, trivial⟩⟩, ?_⟩
  have hnone : ∀ x, ¬ Grounded (fun x y : Bool => x ≠ y) (fun _ => False) (fun _ => True) x := by
    intro x hg
    induction hg with
    | base hr _ => exact hr
    | step _ _ _ ih => exact ih
  exact hnone true

end Omne.Grounding
