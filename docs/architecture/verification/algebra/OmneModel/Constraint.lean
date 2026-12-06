/-
I-7 约束合取，基线不可削弱；I-10 演化分类健全。
公理 P4：约束是状态上的谓词，生效就是合取。
约束集与被接纳的状态集之间是一个反序的 Galois 对应，下面每条治理规则都是它的推论。
-/
namespace Omne.Constraint

variable {St : Type}

abbrev Constraint (St : Type) := St → Prop

/-- 约束的集合。 -/
abbrev CSet (St : Type) := Constraint St → Prop

/-- 约束集的模型：满足集合里每条约束的状态。 -/
def Mod (C : CSet St) : St → Prop :=
  fun s => ∀ c, C c → c s

/-- 状态集的理论：在集合里每个状态上都成立的约束。 -/
def Th (M : St → Prop) : CSet St :=
  fun c => ∀ s, M s → c s

def Sub (C D : CSet St) : Prop := ∀ c, C c → D c

def Union (C D : CSet St) : CSet St := fun c => C c ∨ D c

/-- T-GALOIS-1 模型算子反序。约束越多，被接纳的状态越少。 -/
theorem mod_antitone {C D : CSet St} (h : Sub C D) : ∀ s, Mod D s → Mod C s := by
  intro s hs c hc
  exact hs c (h c hc)

/-- T-GALOIS-2 Galois 对应。 -/
theorem galois (M : St → Prop) (C : CSet St) :
    (∀ s, M s → Mod C s) ↔ Sub C (Th M) := by
  constructor
  · intro hM c hc s hs
    exact hM s hs c hc
  · intro hS s hs c hc
    exact hS c hc s hs

/-- T-GALOIS-3 合取。并集的模型是模型的交。 -/
theorem mod_union (C D : CSet St) (s : St) :
    Mod (Union C D) s ↔ Mod C s ∧ Mod D s := by
  constructor
  · intro h
    exact ⟨fun c hc => h c (Or.inl hc), fun c hc => h c (Or.inr hc)⟩
  · intro ⟨hC, hD⟩ c hc
    cases hc with
    | inl hc => exact hC c hc
    | inr hc => exact hD c hc

/-- T-GALOIS-4 基线不可削弱。有效约束集是派生与显式的并，它接纳的状态都满足派生基线。 -/
theorem baseline_not_weakened (derived explicit : CSet St) :
    ∀ s, Mod (Union derived explicit) s → Mod derived s := by
  intro s hs
  exact ((mod_union derived explicit s).mp hs).1

/-- T-GALOIS-5 放宽安全。新约束集是旧约束集的子集时，已被接纳的状态仍被接纳。 -/
theorem relaxation_safe {C C' : CSet St} (h : Sub C' C) (s : St) : Mod C s → Mod C' s := by
  exact mod_antitone h s

/-- T-GALOIS-6 反例。收紧不安全：存在约束集与状态，加约束之后原状态不再被接纳。 -/
theorem tightening_not_safe :
    ¬ (∀ (C C' : CSet Bool), Sub C C' → ∀ s, Mod C s → Mod C' s) := by
  intro hall
  have hsub : Sub (fun _ => False : CSet Bool) (fun c => c = (fun s => s = true)) :=
    fun _ hc => hc.elim
  have hmod := hall _ _ hsub false (fun _ hc => hc.elim)
  have := hmod (fun s => s = true) rfl
  exact Bool.false_ne_true this

/-- T-GALOIS-7 闭包外延。约束集含于它自己的语义闭包。 -/
theorem closure_extensive (C : CSet St) : Sub C (Th (Mod C)) := by
  intro c hc s hs
  exact hs c hc

/-- T-GALOIS-8 闭包不改变模型。两份声明只要模型相同，就可以互换；演化分类看的是模型，不是写法。 -/
theorem mod_closure (C : CSet St) (s : St) : Mod (Th (Mod C)) s ↔ Mod C s := by
  constructor
  · intro h c hc
    exact h c (closure_extensive C c hc)
  · intro h c hc
    exact hc s h

/-- T-GALOIS-9 演化分类判据。从 C 改到 C' 不需要重查已有数据，当且仅当 C' 的每条约束都是 C 的语义后承。 -/
theorem no_recheck_iff (C C' : CSet St) :
    (∀ s, Mod C s → Mod C' s) ↔ Sub C' (Th (Mod C)) := by
  constructor
  · intro h c hc s hs
    exact h s hs c hc
  · intro h s hs c hc
    exact h c hc s hs

end Omne.Constraint
