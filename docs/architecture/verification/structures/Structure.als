/*
 * 两条结构性质的有界检查。
 *
 * 租户隔离（I-18）：边与它的两个端点同租户、派生关系不跨租户时，
 * 从一个租户的节点出发沿边与派生关系可达的节点都在这个租户里。
 *
 * 派生有根（I-20）：比较「有根」与两种深度一的近似。
 *   depthOneActive  深度一规则：自己有效，并且是原始证据或有一个有效的直接来源。
 *   depthOneToRaw   更严的规则：直接来源里必须有有效的原始证据。
 */
module Structure

sig Tenant {}

abstract sig Node {
  tenant: one Tenant,
  derivedFrom: set Node
}

sig Raw extends Node {}
sig Derived extends Node {}

sig Effective in Node {}

sig Edge {
  src: one Node,
  dst: one Node,
  etenant: one Tenant
}

fact RawHasNoSource { no Raw.derivedFrom }

pred admissionRules {
  all e: Edge | e.src.tenant = e.etenant and e.dst.tenant = e.etenant
  all n: Node | n.derivedFrom.tenant in n.tenant
}

fun step: Node -> Node { ~src.dst + derivedFrom }

assert AdmissionConfinesReach {
  admissionRules implies
    all t: Tenant, n: tenant.t | n.*step in tenant.t
}

assert ReachConfinedWithoutAdmission {
  all t: Tenant, n: tenant.t | n.*step in tenant.t
}

fun effectiveStep: Node -> Node { (Effective <: derivedFrom) :> Effective }

pred grounded[n: Node] {
  n in Effective and some (n.*effectiveStep & Raw)
}

pred depthOneActive[n: Node] {
  n in Effective and (n in Raw or some (n.derivedFrom & Effective))
}

pred depthOneToRaw[n: Node] {
  n in Effective and (n in Raw or some (n.derivedFrom & Raw & Effective))
}

assert WellFoundedAllEffectiveGrounded {
  ((no n: Node | n in n.^derivedFrom) and
   Node in Effective and
   (all d: Derived | some d.derivedFrom))
  implies all n: Node | grounded[n]
}

assert DepthOneActiveNecessary { all n: Node | grounded[n] implies depthOneActive[n] }
assert DepthOneActiveSufficient { all n: Node | depthOneActive[n] implies grounded[n] }
assert DepthOneToRawSufficient { all n: Node | depthOneToRaw[n] implies grounded[n] }
assert DepthOneToRawNecessary { all n: Node | grounded[n] implies depthOneToRaw[n] }

pred someGroundedChain { some d: Derived | grounded[d] and no (d.derivedFrom & Raw) }

check AdmissionConfinesReach for 5
check ReachConfinedWithoutAdmission for 5
check WellFoundedAllEffectiveGrounded for 6
check DepthOneActiveNecessary for 5
check DepthOneActiveSufficient for 5
check DepthOneToRawSufficient for 5
check DepthOneToRawNecessary for 5
run someGroundedChain for 5
