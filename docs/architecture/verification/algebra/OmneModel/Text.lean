/-
I-27 文本为底；I-28 结构不替换文本；I-29 路径唯一。
公理 P12：空声明是演化序的底元，它接纳文本。
文本条目是图上的节点。类型标签 `none` 表示元模型自带的文本基类型。
-/
namespace Omne.Text

variable {I V P T : Type} [DecidableEq I]

/-- 现行状态：标识到值的部分映射。 -/
abbrev State (I V : Type) := I → Option V

/-- 一个原子效果：把标识置为某值，或删除它。 -/
def applyOne (s : State I V) (e : I × Option V) : State I V :=
  fun i => if i = e.1 then e.2 else s i

def applyAll (s : State I V) (es : List (I × Option V)) : State I V :=
  es.foldl applyOne s

/-- T-TEXT-1 框架性质。一批效果没有以之为目标的标识，值不变。 -/
theorem frame (s : State I V) (es : List (I × Option V)) (i : I)
    (h : ∀ e, e ∈ es → e.1 ≠ i) : applyAll s es i = s i := by
  induction es generalizing s with
  | nil => rfl
  | cons e es ih =>
    have hrest : ∀ e', e' ∈ es → e'.1 ≠ i := fun e' he' => h e' (List.mem_cons_of_mem _ he')
    have hne : i ≠ e.1 := fun heq => h e List.mem_cons_self heq.symm
    simp only [applyAll, List.foldl_cons] at ih ⊢
    rw [ih (applyOne s e) hrest]
    simp [applyOne, hne]

/-- T-TEXT-2 结构不替换文本。一批效果都不以文本条目为目标时，每个文本条目原样留着。 -/
theorem structure_keeps_text (isText : I → Bool) (s : State I V) (es : List (I × Option V))
    (h : ∀ e, e ∈ es → isText e.1 = false) (i : I) (hi : isText i = true) :
    applyAll s es i = s i := by
  apply frame
  intro e he heq
  have := h e he
  rw [heq, hi] at this
  cases this

/-- 路径唯一：两个现行条目路径相同，则它们是同一个条目。 -/
def PathUnique (path : V → P) (s : State I V) : Prop :=
  ∀ i j v w, s i = some v → s j = some w → path v = path w → i = j

/-- T-TEXT-3 写入保持路径唯一。前提是这个路径没有被别的条目占着。 -/
theorem put_keeps_unique (path : V → P) (s : State I V) (i : I) (v : V)
    (hu : PathUnique path s)
    (hfree : ∀ j w, s j = some w → path w = path v → j = i) :
    PathUnique path (applyOne s (i, some v)) := by
  intro a b x y ha hb hp
  unfold applyOne at ha hb
  by_cases hai : a = i <;> by_cases hbi : b = i
  · rw [hai, hbi]
  · simp only [hai, ite_true, Option.some.injEq] at ha
    simp only [hbi, ite_false] at hb
    rw [← ha] at hp
    rw [hai]
    exact (hfree b y hb hp.symm).symm
  · simp only [hai, ite_false] at ha
    simp only [hbi, ite_true, Option.some.injEq] at hb
    rw [← hb] at hp
    rw [hbi]
    exact hfree a x ha hp
  · simp only [hai, ite_false] at ha
    simp only [hbi, ite_false] at hb
    exact hu a b x y ha hb hp

/-- T-TEXT-4 删除保持路径唯一。 -/
theorem delete_keeps_unique (path : V → P) (s : State I V) (i : I)
    (hu : PathUnique path s) : PathUnique path (applyOne s (i, none)) := by
  intro a b x y ha hb hp
  unfold applyOne at ha hb
  by_cases hai : a = i
  · simp [hai] at ha
  · by_cases hbi : b = i
    · simp [hbi] at hb
    · simp only [hai, ite_false] at ha
      simp only [hbi, ite_false] at hb
      exact hu a b x y ha hb hp

/-- T-TEXT-5 移动不改身份。在同一个标识上换路径，条目仍在这个标识上，别的条目不动。 -/
theorem move_keeps_identity (s : State I V) (i : I) (v' : V) :
    applyOne s (i, some v') i = some v' ∧ ∀ j, j ≠ i → applyOne s (i, some v') j = s j := by
  refine ⟨by simp [applyOne], ?_⟩
  intro j hj
  simp [applyOne, hj]

/-- T-TEXT-6 反例。不查路径是否被占就写入，会让两个条目共用一个路径。 -/
theorem unchecked_put_breaks :
    ∃ (s : State Nat Nat) (i v : Nat),
      PathUnique (fun x : Nat => x) s ∧ ¬ PathUnique (fun x : Nat => x) (applyOne s (i, some v)) := by
  refine ⟨fun i => if i = 0 then some 7 else none, 1, 7, ?_, ?_⟩
  · intro i j v w hi hj _
    by_cases h0 : i = 0 <;> by_cases h1 : j = 0 <;> simp_all
  · intro h
    have := h 0 1 7 7 (by simp [applyOne]) (by simp [applyOne]) rfl
    omega

/-- 一个声明接纳哪些类型标签。文本基类型总被接纳，声明出来的类型要在声明里。 -/
def admits [DecidableEq T] (declared : List T) : Option T → Bool
  | none => true
  | some t => declared.contains t

/-- T-TEXT-7 文本为底。任何声明都接纳文本，空声明也是。 -/
theorem text_always_admitted [DecidableEq T] (declared : List T) :
    admits declared none = true := rfl

/-- T-TEXT-8 空声明不接纳任何声明出来的类型。原件的内置接纳在 Content 与元模型里另有样例。 -/
theorem empty_admits_no_declared_type [DecidableEq T] (t : T) :
    admits ([] : List T) (some t) = false := by
  simp [admits]

/-- T-TEXT-9 增长保持接纳。声明只增不减时，原来被接纳的类型标签仍被接纳。 -/
theorem growth_keeps_admitted [DecidableEq T] (d d' : List T) (h : ∀ t, t ∈ d → t ∈ d')
    (x : Option T) (hx : admits d x = true) : admits d' x = true := by
  cases x with
  | none => rfl
  | some t =>
    simp only [admits, List.contains_iff_mem] at hx ⊢
    exact h t hx

/-- T-TEXT-10 空声明是底元。空声明接纳的，任何声明都接纳。 -/
theorem empty_is_bottom [DecidableEq T] (d : List T) (x : Option T)
    (hx : admits ([] : List T) x = true) : admits d x = true :=
  growth_keeps_admitted [] d (fun _ ht => by cases ht) x hx

/-- 一个文本条目的现行版本：版本号与正文的行。 -/
structure Item (L : Type) where
  ver : Nat
  body : List L

/-- 盲覆盖：不看版本，整篇换掉。 -/
def overwrite {L : Type} (new : List L) (s : Item L) : Item L :=
  ⟨s.ver + 1, new⟩

/-- 带版本的覆盖：所基于的版本仍是现行版本才换，否则原样不动并报冲突。 -/
def casWrite {L : Type} (expected : Nat) (new : List L) (s : Item L) : Item L × Bool :=
  if s.ver = expected then (⟨s.ver + 1, new⟩, true) else (s, false)

/-- 追加：新正文由现行正文算出。 -/
def append {L : Type} (extra : List L) (s : Item L) : Item L :=
  ⟨s.ver + 1, s.body ++ extra⟩

/-- T-TEXT-11 过期的覆盖被拒，条目不变。 -/
theorem stale_write_rejected {L : Type} (expected : Nat) (new : List L) (s : Item L)
    (h : s.ver ≠ expected) : casWrite expected new s = (s, false) := by
  simp [casWrite, h]

/-- T-TEXT-12 两个写者基于同一个版本，先到的生效，后到的被拒。没有静默丢失。 -/
theorem second_writer_conflicts {L : Type} (a b : List L) (s : Item L) :
    (casWrite s.ver b (casWrite s.ver a s).1).2 = false ∧
    (casWrite s.ver b (casWrite s.ver a s).1).1.body = a := by
  simp [casWrite]

/-- T-TEXT-13 追加不丢行。无论次序，两次追加之后原有的行与两批新行都在。 -/
theorem appends_both_land {L : Type} (a b : List L) (s : Item L) (x : L)
    (hx : x ∈ s.body ∨ x ∈ a ∨ x ∈ b) :
    x ∈ (append b (append a s)).body ∧ x ∈ (append a (append b s)).body := by
  simp only [append, List.mem_append]
  rcases hx with h | h | h <;> simp [h]

/-- T-TEXT-14 反例。两个写者各读到同一篇正文、各加一行再盲覆盖，先写的那一行丢了。 -/
theorem blind_overwrite_loses :
    ∃ (s : Item Nat) (a b : Nat),
      a ∉ (overwrite (s.body ++ [b]) (overwrite (s.body ++ [a]) s)).body := by
  exact ⟨⟨0, []⟩, 1, 2, by decide⟩

end Omne.Text
