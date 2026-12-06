/-
I-8 增量判定等价于全量判定。
前状态满足一个原子性质时，加一条边之后是否仍满足，只取决于这条边的端点附近
（函数性、逆函数性），或一次可达性查询（无环）。
-/
import OmneModel.Shape

namespace Omne.Incremental

open Omne.Shape

variable {V : Type}

def addEdge (E : Rel V) (u v : V) : Rel V :=
  fun a b => E a b ∨ (a = u ∧ b = v)

def removeEdge (E : Rel V) (u v : V) : Rel V :=
  fun a b => E a b ∧ ¬ (a = u ∧ b = v)

theorem path_mono {E E' : Rel V} (hE : ∀ a b, E a b → E' a b) {a b : V}
    (h : Path E a b) : Path E' a b := by
  induction h with
  | single he => exact Path.single (hE _ _ he)
  | cons he _ ih => exact Path.cons (hE _ _ he) ih

theorem reach_mono {E E' : Rel V} (hE : ∀ a b, E a b → E' a b) {a b : V}
    (h : Reach E a b) : Reach E' a b := by
  induction h with
  | refl => exact Reach.refl _
  | step he _ ih => exact Reach.step (hE _ _ he) ih

theorem path_of_edge_reach {E : Rel V} {a b c : V} (he : E a b) (hr : Reach E b c) :
    Path E a c := by
  induction hr generalizing a with
  | refl => exact Path.single he
  | step he' _ ih => exact Path.cons he (ih he')

/-- 新图里的路径要么是旧图里的路径，要么经过新边一次：先到 u，再从 v 出发。 -/
theorem path_addEdge (E : Rel V) (u v : V) {a b : V} (h : Path (addEdge E u v) a b) :
    Path E a b ∨ (Reach E a u ∧ Reach E v b) := by
  induction h with
  | single he =>
    rcases he with he | ⟨rfl, rfl⟩
    · exact Or.inl (Path.single he)
    · exact Or.inr ⟨Reach.refl _, Reach.refl _⟩
  | cons he _ ih =>
    rcases he with he | ⟨rfl, rfl⟩
    · rcases ih with hp | ⟨hbu, hvc⟩
      · exact Or.inl (Path.cons he hp)
      · exact Or.inr ⟨Reach.step he hbu, hvc⟩
    · rcases ih with hp | ⟨_, hvc⟩
      · exact Or.inr ⟨Reach.refl _, path_reach hp⟩
      · exact Or.inr ⟨Reach.refl _, hvc⟩

/-- T-INCR-1 函数性的局部判据。只看 u 现有的出边。 -/
theorem functional_incremental (E : Rel V) (u v : V) (h : sat E .functional) :
    sat (addEdge E u v) .functional ↔ ∀ w, E u w → w = v := by
  constructor
  · intro h' w hw
    exact h' u w v (Or.inl hw) (Or.inr ⟨rfl, rfl⟩)
  · intro hloc x y z hy hz
    rcases hy with hy | ⟨rfl, rfl⟩ <;> rcases hz with hz | ⟨hzu, rfl⟩
    · exact h x y z hy hz
    · subst hzu; exact hloc y hy
    · exact (hloc z hz).symm
    · rfl

/-- T-INCR-2 逆函数性的局部判据。只看 v 现有的入边。 -/
theorem invFunctional_incremental (E : Rel V) (u v : V) (h : sat E .invFunctional) :
    sat (addEdge E u v) .invFunctional ↔ ∀ w, E w v → w = u := by
  constructor
  · intro h' w hw
    exact h' w u v (Or.inl hw) (Or.inr ⟨rfl, rfl⟩)
  · intro hloc x y z hx hy
    rcases hx with hx | ⟨rfl, rfl⟩ <;> rcases hy with hy | ⟨rfl, hzv⟩
    · exact h x y z hx hy
    · subst hzv; exact hloc x hx
    · exact (hloc y hy).symm
    · rfl

/-- T-INCR-3 无环的增量判据。加边 (u, v) 之后仍无环，当且仅当原图里 v 到不了 u。 -/
theorem acyclic_incremental (E : Rel V) (u v : V) (h : sat E .acyclic) :
    sat (addEdge E u v) .acyclic ↔ ¬ Reach E v u := by
  constructor
  · intro h' hvu
    exact h' u (path_of_edge_reach (Or.inr ⟨rfl, rfl⟩) (reach_mono (fun _ _ he => Or.inl he) hvu))
  · intro hnr x hx
    rcases path_addEdge E u v hx with hp | ⟨hxu, hvx⟩
    · exact h x hp
    · exact hnr (reach_trans hvx hxu)

/-- T-INCR-4 删边保持三个原子性质。删边不需要任何拓扑检查。 -/
theorem remove_preserves (E : Rel V) (u v : V) (a : Atom) :
    sat E a → sat (removeEdge E u v) a := by
  cases a with
  | functional => intro h x y z hy hz; exact h x y z hy.1 hz.1
  | invFunctional => intro h x y z hx hy; exact h x y z hx.1 hy.1
  | acyclic => intro h x hx; exact h x (path_mono (fun _ _ he => he.1) hx)

/-- T-INCR-5 反例。前状态已经有环时，「v 到不了 u」推不出加边后无环。
所以增量判据依赖「前状态满足约束」这个前提，这正是归纳不变式的形状。 -/
theorem acyclic_needs_pre :
    ∃ (E : Rel Nat) (u v : Nat), ¬ Reach E v u ∧ ¬ sat (addEdge E u v) .acyclic := by
  refine ⟨fun a b => a = 5 ∧ b = 5, 0, 1, ?_, ?_⟩
  · intro hr
    cases hr with
    | step he _ => exact absurd he.1 (by decide)
  · intro hacyc
    exact hacyc 5 (Path.single (Or.inl ⟨rfl, rfl⟩))

end Omne.Incremental
