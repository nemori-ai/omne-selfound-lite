/-
拓扑形状是关系的原子性质的集合。形状之间的放宽关系就是集合包含。
I-7、I-10 在拓扑约束上的实例。
边的方向约定：森林里边从子指向父。
-/
namespace Omne.Shape

variable {V : Type}

abbrev Rel (V : Type) := V → V → Prop

/-- 自反传递闭包：零步或多步可达。 -/
inductive Reach (E : Rel V) : V → V → Prop where
  | refl (a : V) : Reach E a a
  | step {a b c : V} : E a b → Reach E b c → Reach E a c

/-- 传递闭包：至少一步可达。 -/
inductive Path (E : Rel V) : V → V → Prop where
  | single {a b : V} : E a b → Path E a b
  | cons {a b c : V} : E a b → Path E b c → Path E a c

inductive Atom where
  | functional
  | invFunctional
  | acyclic
  deriving DecidableEq

/-- 原子性质的含义。 -/
def sat (E : Rel V) : Atom → Prop
  | .functional => ∀ x y z, E x y → E x z → y = z
  | .invFunctional => ∀ x y z, E x z → E y z → x = y
  | .acyclic => ∀ x, ¬ Path E x x

/-- 形状：一组原子性质。 -/
abbrev Shape := Atom → Bool

def satShape (E : Rel V) (sh : Shape) : Prop :=
  ∀ a, sh a = true → sat E a

/-- sh' 是 sh 的放宽：sh' 要求的原子性质都在 sh 里。 -/
def Relaxes (sh' sh : Shape) : Prop :=
  ∀ a, sh' a = true → sh a = true

def directed : Shape := fun _ => false
def dag : Shape := fun a => decide (a = .acyclic)
def forest : Shape := fun a => decide (a = .functional ∨ a = .acyclic)
def chain : Shape := fun _ => true

/-- T-SHAPE-1 放宽安全。满足较强形状的图满足它的任何放宽。 -/
theorem relax_safe (E : Rel V) {sh sh' : Shape} (h : Relaxes sh' sh) :
    satShape E sh → satShape E sh' := by
  intro hs a ha
  exact hs a (h a ha)

/-- T-SHAPE-2 放宽是偏序里的传递关系。 -/
theorem relaxes_trans {a b c : Shape} (h₁ : Relaxes a b) (h₂ : Relaxes b c) : Relaxes a c := by
  intro x hx
  exact h₂ x (h₁ x hx)

/-- T-SHAPE-3 链放宽到森林，森林放宽到 DAG，DAG 放宽到一般有向图。 -/
theorem ladder : Relaxes forest chain ∧ Relaxes dag forest ∧ Relaxes directed dag := by
  refine ⟨fun _ _ => rfl, ?_, fun _ hx => Bool.noConfusion hx⟩
  intro a ha
  cases a <;> simp_all [dag, forest]

/-- T-SHAPE-4 反例。收紧不安全：存在满足 DAG 但不满足森林的图。 -/
theorem tighten_not_safe : ∃ (E : Rel Nat), satShape E dag ∧ ¬ satShape E forest := by
  refine ⟨fun a b => a = 0 ∧ 0 < b, ?_, ?_⟩
  · intro a ha
    cases a with
    | functional => simp [dag] at ha
    | invFunctional => simp [dag] at ha
    | acyclic =>
      intro x hx
      have hlt : ∀ a b, Path (fun a b : Nat => a = 0 ∧ 0 < b) a b → a < b := by
        intro a b hp
        induction hp with
        | single he => exact he.1 ▸ he.2
        | cons he _ ih => exact Nat.lt_trans (he.1 ▸ he.2) ih
      exact Nat.lt_irrefl x (hlt x x hx)
  · intro hs
    have hf := hs .functional (by decide)
    have := hf 0 1 2 ⟨rfl, by decide⟩ ⟨rfl, by decide⟩
    exact absurd this (by decide)

/-- T-SHAPE-5 一步可达蕴含零步或多步可达。 -/
theorem path_reach {E : Rel V} {a b : V} (h : Path E a b) : Reach E a b := by
  induction h with
  | single he => exact Reach.step he (Reach.refl _)
  | cons he _ ih => exact Reach.step he ih

/-- T-SHAPE-6 可达关系可拼接。 -/
theorem reach_trans {E : Rel V} {a b c : V} (h₁ : Reach E a b) (h₂ : Reach E b c) :
    Reach E a c := by
  induction h₁ with
  | refl => exact h₂
  | step he _ ih => exact Reach.step he (ih h₂)

end Omne.Shape
