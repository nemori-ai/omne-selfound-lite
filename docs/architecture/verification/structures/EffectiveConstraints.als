/*
 * 有效规格集的两种语义。守 I-7：约束合取，基线不可削弱。
 *
 * 一个森林类型的边，派生基线是两条 ERROR 级规格：函数性与无环。
 * 显式规格可以登记在同一个身份上，严重度由登记者给。
 *
 * override     覆盖语义：同一身份上，显式规格顶替派生规格。
 * conjunction  合取语义：两者都生效。
 *
 * 只有 ERROR 级的违反才拒绝写入。
 */
module EffectiveConstraints

abstract sig Severity {}
one sig ERROR, WARNING extends Severity {}

abstract sig Origin {}
one sig DerivedOrigin, ExplicitOrigin extends Origin {}

abstract sig Atom {}
one sig Functional, Acyclic extends Atom {}

sig Node {}

one sig Forest {
  edges: Node -> Node
}

sig Spec {
  origin: one Origin,
  atom: one Atom,
  severity: one Severity
}

fact Registry {
  all a: Atom | one s: Spec | s.origin = DerivedOrigin and s.atom = a
  all s: Spec | s.origin = DerivedOrigin implies s.severity = ERROR
  all a: Atom | lone s: Spec | s.origin = ExplicitOrigin and s.atom = a
}

pred holds[a: Atom] {
  a = Functional implies (all n: Node | lone n.(Forest.edges))
  a = Acyclic implies (no n: Node | n in n.^(Forest.edges))
}

fun effectiveOverride: set Spec {
  { s: Spec |
      s.origin = ExplicitOrigin or
      (s.origin = DerivedOrigin and
       no t: Spec | t.origin = ExplicitOrigin and t.atom = s.atom) }
}

fun effectiveConjunction: set Spec { Spec }

pred admitted[eff: set Spec] {
  all s: eff | s.severity = ERROR implies holds[s.atom]
}

pred baselineHolds { holds[Functional] and holds[Acyclic] }

assert OverrideKeepsBaseline {
  admitted[effectiveOverride] implies baselineHolds
}

assert ConjunctionKeepsBaseline {
  admitted[effectiveConjunction] implies baselineHolds
}

assert ConjunctionAtLeastAsStrict {
  admitted[effectiveConjunction] implies admitted[effectiveOverride]
}

pred nonTrivialForest { some Forest.edges and baselineHolds and some s: Spec | s.origin = ExplicitOrigin }

check OverrideKeepsBaseline for 4
check ConjunctionKeepsBaseline for 4
check ConjunctionAtLeastAsStrict for 4
run nonTrivialForest for 4
