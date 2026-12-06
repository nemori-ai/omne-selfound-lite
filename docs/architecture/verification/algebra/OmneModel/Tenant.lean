/-
I-18 租户不干涉。公理 P6：全局状态是按租户索引的积。
隔离由存储的类型结构给出，不由每条查询各自记得加过滤条件给出。
-/
namespace Omne.Tenant

variable {T G A I O : Type} [DecidableEq T]

/-- 全局存储：每个租户一张图。 -/
abbrev Store (T G : Type) := T → G

def read (q : G → A) (t : T) (σ : Store T G) : A := q (σ t)

def write (w : G → G) (t : T) (σ : Store T G) : Store T G :=
  fun t' => if t' = t then w (σ t') else σ t'

/-- T-TENANT-1 读不干涉。租户 t 的读结果只取决于 t 自己的图。 -/
theorem read_noninterference (q : G → A) (t : T) (σ σ' : Store T G) (h : σ t = σ' t) :
    read q t σ = read q t σ' := by
  simp [read, h]

/-- T-TENANT-2 写受限。租户 t 的写不改变别的租户的图。 -/
theorem write_confined (w : G → G) (t t' : T) (σ : Store T G) (h : t' ≠ t) :
    write w t σ t' = σ t' := by
  simp [write, h]

/-- T-TENANT-3 别的租户看不见这次写。 -/
theorem write_invisible_to_others (q : G → A) (w : G → G) (t t' : T) (σ : Store T G)
    (h : t' ≠ t) : read q t' (write w t σ) = read q t' σ := by
  simp [read, write, h]

/-- T-TENANT-4 存在性不可区分。按标识查找的结果不随别的租户里有没有这个标识而变。 -/
theorem lookup_indistinguishable (find : G → I → Option O) (t : T) (i : I)
    (σ σ' : Store T G) (h : σ t = σ' t) :
    read (fun g => find g i) t σ = read (fun g => find g i) t σ' := by
  simp [read, h]

/-- T-TENANT-5 写后读己。租户读到自己刚写入的结果。 -/
theorem read_own_write (q : G → A) (w : G → G) (t : T) (σ : Store T G) :
    read q t (write w t σ) = q (w (σ t)) := by
  simp [read, write]

/-- 共享存储：所有租户的记录放在一张表里，靠过滤条件隔离。 -/
def sharedRead (filterOn : Bool) (t : Bool) (σ : List (Bool × Nat)) : List Nat :=
  ((if filterOn then σ.filter (fun p => p.1 = t) else σ).map (fun p => p.2))

/-- T-TENANT-6 反例。共享存储里漏掉过滤条件，读结果就随别的租户的数据而变。 -/
theorem shared_store_leaks :
    ∃ (σ σ' : List (Bool × Nat)),
      sharedRead true true σ = sharedRead true true σ' ∧
      sharedRead false true σ ≠ sharedRead false true σ' := by
  exact ⟨[(true, 1)], [(true, 1), (false, 2)], by decide, by decide⟩

end Omne.Tenant
