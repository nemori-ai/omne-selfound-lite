/-
I-38 原件按摘要寻址且只增；I-39 内容权威独立；I-40 抽取可归因。
原件字节按摘要寻址，只写一次；抽取产物指回源版本与区间。
-/
namespace Omne.Content

/-- 内容存储：摘要到字节。一个摘要至多一份字节。 -/
abbrev Store := Nat → Option (List Nat)

/-- 按摘要取字节。 -/
def get (s : Store) (d : Nat) : Option (List Nat) := s d

/-- 按摘要写入。已有摘要时保留原来的字节，所以写入从不覆盖。 -/
def put (s : Store) (d : Nat) (bytes : List Nat) : Store :=
  fun x => if x = d then some (match s d with | some old => old | none => bytes) else s x

/-- T-CONTENT-1 新摘要写入之后可取回。 -/
theorem put_new (s : Store) (d : Nat) (bytes : List Nat) (h : s d = none) :
    get (put s d bytes) d = some bytes := by
  simp [put, get, h]

/-- T-CONTENT-2 已有摘要的字节不被覆盖。 -/
theorem put_keeps_old (s : Store) (d : Nat) (old bytes : List Nat) (h : s d = some old) :
    get (put s d bytes) d = some old := by
  simp [put, get, h]

/-- T-CONTENT-3 写入按摘要幂等。 -/
theorem put_idempotent (s : Store) (d : Nat) (bytes : List Nat) :
    put (put s d bytes) d bytes = put s d bytes := by
  funext x
  by_cases hx : x = d
  · subst hx
    simp [put]
  · simp [put, hx]

/-- T-CONTENT-4 写一个摘要不改变别的摘要。 -/
theorem put_preserves_other (s : Store) (d d' : Nat) (bytes : List Nat) (h : d' ≠ d) :
    get (put s d bytes) d' = get s d' := by
  simp [put, get, h]

/-- T-CONTENT-5 缺失的摘要是空，不是空字节。 -/
theorem missing_is_none (s : Store) (d : Nat) (h : s d = none) : get s d = none := h

/-- 不按摘要保护地覆盖。 -/
def blindPut (s : Store) (d : Nat) (bytes : List Nat) : Store :=
  fun x => if x = d then some bytes else s x

/-- T-CONTENT-6 盲覆盖会改变同一个摘要的读结果。 -/
theorem blind_put_changes :
    ∃ (s : Store) (d : Nat) (old new : List Nat),
      get s d = some old ∧ old ≠ new ∧ get (blindPut s d new) d = some new := by
  refine ⟨fun x => if x = 0 then some [1] else none, 0, [1], [2], ?_, ?_, ?_⟩
  · simp [get]
  · decide
  · simp [blindPut, get]

/-- 抽取产物：源、版本、区间、正文、回执。 -/
structure Artifact where
  sourceId : Nat
  sourceVer : Nat
  lo : Nat
  hi : Nat
  body : List Nat
  receipt : Nat

/-- 依据是否有效：源在它被引用的那个版本上仍然有效。 -/
def grounded (a : Artifact) (effective : Nat → Nat → Bool) : Bool :=
  effective a.sourceId a.sourceVer

/-- T-CONTENT-7 源失效之后，抽取产物不再有依据。 -/
theorem erased_source_loses_grounding (a : Artifact) (effective : Nat → Nat → Bool)
    (h : effective a.sourceId a.sourceVer = false) : grounded a effective = false := h

/-- T-CONTENT-8 引用的是源版本，不是源的当前位置。 -/
theorem citation_uses_pinned_version (a : Artifact) :
    grounded a (fun _ v => decide (v = a.sourceVer)) = true := by
  simp [grounded]

end Omne.Content
