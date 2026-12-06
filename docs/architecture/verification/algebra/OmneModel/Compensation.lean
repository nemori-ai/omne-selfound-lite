/-
I-3 原子可见，补偿路线。把「逐条应用，失败后按后进先出补偿」写成代数，
证明它在串行前提下恢复原状态，并给出两个前提各自不可去掉的反例。
-/
namespace Omne.Compensation

variable {S : Type}

/-- 一条变更。在状态上是偏函数；成功时给出新状态与它的补偿函数。 -/
abbrev Mut (S : Type) := S → Option (S × (S → S))

/-- 补偿健全：补偿把新状态带回旧状态。 -/
def Sound (m : Mut S) : Prop :=
  ∀ s s' u, m s = some (s', u) → u s' = s

/-- 顺序执行，遇到第一条失败就停。返回到达的状态、补偿栈（最近的在栈顶）、是否全部成功。 -/
def exec : List (Mut S) → S → List (S → S) → S × List (S → S) × Bool
  | [], s, us => (s, us, true)
  | m :: ms, s, us =>
    match m s with
    | some (s', u) => exec ms s' (u :: us)
    | none => (s, us, false)

/-- 按栈序（后进先出）执行补偿。 -/
def rollback : List (S → S) → S → S
  | [], s => s
  | u :: us, s => rollback us (u s)

/-- 事务：全部成功就留在到达的状态，否则回滚。 -/
def transact (ms : List (Mut S)) (s : S) : S :=
  if (exec ms s []).2.2 then (exec ms s []).1
  else rollback (exec ms s []).2.1 (exec ms s []).1

/-- T-COMP-1 后进先出的回滚恢复原状态。不论执行停在哪一条。 -/
theorem lifo_restores (ms : List (Mut S)) (h : ∀ m, m ∈ ms → Sound m) (s : S) :
    rollback (exec ms s []).2.1 (exec ms s []).1 = s := by
  suffices hgen : ∀ (ms : List (Mut S)), (∀ m, m ∈ ms → Sound m) → ∀ s us,
      rollback (exec ms s us).2.1 (exec ms s us).1 = rollback us s from
    hgen ms h s []
  intro ms
  induction ms with
  | nil => intro _ s us; rfl
  | cons m ms ih =>
    intro hs s us
    unfold exec
    cases hm : m s with
    | none => rfl
    | some p =>
      obtain ⟨s', u⟩ := p
      simp only
      rw [ih (fun m' hm' => hs m' (List.mem_cons_of_mem _ hm')) s' (u :: us)]
      show rollback us (u s') = rollback us s
      rw [hs m List.mem_cons_self s s' u hm]

/-- T-COMP-2 全有或全无。 -/
theorem all_or_nothing (ms : List (Mut S)) (h : ∀ m, m ∈ ms → Sound m) (s : S) :
    transact ms s = s ∨ ((exec ms s []).2.2 = true ∧ transact ms s = (exec ms s []).1) := by
  unfold transact
  cases hb : (exec ms s []).2.2 with
  | true => exact Or.inr ⟨rfl, rfl⟩
  | false => exact Or.inl (lifo_restores ms h s)

/-- T-COMP-3 反例。补偿不健全时，回滚不恢复原状态。 -/
theorem unsound_breaks :
    ∃ (ms : List (Mut Nat)) (s : Nat),
      rollback (exec ms s []).2.1 (exec ms s []).1 ≠ s := by
  exact ⟨[fun s => some (s + 1, fun x => x)], 0, by decide⟩

/-- T-COMP-4 反例。补偿各自健全，但另一个事务在应用与回滚之间写入时，
回滚抹掉对方已提交的写入。所以补偿路线需要按分区串行化这个前提。 -/
theorem interleaving_breaks :
    ∃ (m : Mut Nat) (other : Nat → Nat) (s s' : Nat) (u : Nat → Nat),
      Sound m ∧ m s = some (s', u) ∧ u (other s') ≠ other s := by
  refine ⟨fun s => some (s + 1, fun x => x - 1), fun _ => 100, 0, 1, fun x => x - 1, ?_, rfl, by decide⟩
  intro s s' u hm
  simp only [Option.some.injEq, Prod.mk.injEq] at hm
  obtain ⟨h1, h2⟩ := hm
  subst h1 h2
  simp

end Omne.Compensation
