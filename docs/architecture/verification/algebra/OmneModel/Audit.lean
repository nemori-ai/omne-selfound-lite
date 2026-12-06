import OmneModel.Replay
import OmneModel.Projection
import OmneModel.Receipt
import OmneModel.Compensation
import OmneModel.Transaction
import OmneModel.Constraint
import OmneModel.Shape
import OmneModel.Incremental
import OmneModel.Tenant
import OmneModel.Identity
import OmneModel.Grounding
import OmneModel.Temporal
import OmneModel.Aggregate
import OmneModel.TopK
import OmneModel.Capability
import OmneModel.Text
import OmneModel.Content
import OmneModel.Policy

/-! 公理审计：对骨架里的每条定理打印它依赖的公理。 -/

#print axioms Omne.Replay.replay_append
#print axioms Omne.Replay.replay_split
#print axioms Omne.Replay.gap_changes_result
#print axioms Omne.Replay.order_matters
#print axioms Omne.Projection.deliver_consistent
#print axioms Omne.Projection.prefix_consistent
#print axioms Omne.Projection.wm_monotone
#print axioms Omne.Projection.deliver_old_noop
#print axioms Omne.Projection.rebuild_eq
#print axioms Omne.Projection.in_order_complete
#print axioms Omne.Projection.gate_sound
#print axioms Omne.Projection.blind_breaks
#print axioms Omne.Receipt.replay_returns_original
#print axioms Omne.Receipt.conflict_no_effect
#print axioms Omne.Receipt.at_most_once
#print axioms Omne.Receipt.other_keys_untouched
#print axioms Omne.Receipt.naive_double_applies
#print axioms Omne.Compensation.lifo_restores
#print axioms Omne.Compensation.all_or_nothing
#print axioms Omne.Compensation.unsound_breaks
#print axioms Omne.Compensation.interleaving_breaks
#print axioms Omne.Transaction.commit_keeps_ok
#print axioms Omne.Transaction.log_keeps_ok
#print axioms Omne.Transaction.commit_all_or_nothing
#print axioms Omne.Transaction.rejected_leaves_no_trace
#print axioms Omne.Transaction.unchecked_breaks
#print axioms Omne.Constraint.mod_antitone
#print axioms Omne.Constraint.galois
#print axioms Omne.Constraint.mod_union
#print axioms Omne.Constraint.baseline_not_weakened
#print axioms Omne.Constraint.relaxation_safe
#print axioms Omne.Constraint.tightening_not_safe
#print axioms Omne.Constraint.closure_extensive
#print axioms Omne.Constraint.mod_closure
#print axioms Omne.Constraint.no_recheck_iff
#print axioms Omne.Shape.relax_safe
#print axioms Omne.Shape.relaxes_trans
#print axioms Omne.Shape.ladder
#print axioms Omne.Shape.tighten_not_safe
#print axioms Omne.Shape.path_reach
#print axioms Omne.Shape.reach_trans
#print axioms Omne.Incremental.functional_incremental
#print axioms Omne.Incremental.invFunctional_incremental
#print axioms Omne.Incremental.acyclic_incremental
#print axioms Omne.Incremental.remove_preserves
#print axioms Omne.Incremental.acyclic_needs_pre
#print axioms Omne.Tenant.read_noninterference
#print axioms Omne.Tenant.write_confined
#print axioms Omne.Tenant.write_invisible_to_others
#print axioms Omne.Tenant.lookup_indistinguishable
#print axioms Omne.Tenant.read_own_write
#print axioms Omne.Tenant.shared_store_leaks
#print axioms Omne.Identity.wf_empty
#print axioms Omne.Identity.wf_step
#print axioms Omne.Identity.wf_run
#print axioms Omne.Identity.dead_forever
#print axioms Omne.Identity.never_reused
#print axioms Omne.Identity.next_monotone
#print axioms Omne.Identity.add_is_fresh
#print axioms Omne.Identity.allocated_stays
#print axioms Omne.Identity.name_addressing_reuses
#print axioms Omne.Grounding.grounded_of_wf
#print axioms Omne.Grounding.grounded_mono
#print axioms Omne.Grounding.grounded_eff
#print axioms Omne.Grounding.retraction_ungrounds
#print axioms Omne.Grounding.cycle_not_grounded
#print axioms Omne.Grounding.depth_one_incomplete
#print axioms Omne.Temporal.asOf_stable
#print axioms Omne.Temporal.axes_commute
#print axioms Omne.Temporal.known_monotone
#print axioms Omne.Temporal.late_correction
#print axioms Omne.Temporal.overwrite_breaks
#print axioms Omne.Aggregate.total_aggregate
#print axioms Omne.Aggregate.key_present
#print axioms Omne.Aggregate.no_phantom
#print axioms Omne.Aggregate.project_bounded
#print axioms Omne.Aggregate.project_honest
#print axioms Omne.Aggregate.project_total
#print axioms Omne.Aggregate.silent_truncation_hides
#print axioms Omne.TopK.filterThenTake_full
#print axioms Omne.TopK.takeThenFilter_le
#print axioms Omne.TopK.takeThenFilter_short
#print axioms Omne.TopK.refill_converges
#print axioms Omne.TopK.refill_early_stop
#print axioms Omne.Grounding.depth_one_necessary
#print axioms Omne.Grounding.depth_one_not_sufficient
#print axioms Omne.Capability.covered_iff
#print axioms Omne.Capability.missing_exact
#print axioms Omne.Capability.servable_iff
#print axioms Omne.Capability.unservable_names_gap
#print axioms Omne.Capability.add_backend_keeps_covered
#print axioms Omne.Capability.add_backend_keeps_servable
#print axioms Omne.Capability.assign_sound
#print axioms Omne.Capability.assign_total
#print axioms Omne.Capability.add_backend_keeps_plan
#print axioms Omne.Capability.remove_backend_can_break
#print axioms Omne.Capability.unique_authority
#print axioms Omne.Capability.two_logs_ambiguous
#print axioms Omne.Capability.rebuild_agrees
#print axioms Omne.Text.frame
#print axioms Omne.Text.structure_keeps_text
#print axioms Omne.Text.put_keeps_unique
#print axioms Omne.Text.delete_keeps_unique
#print axioms Omne.Text.move_keeps_identity
#print axioms Omne.Text.unchecked_put_breaks
#print axioms Omne.Text.text_always_admitted
#print axioms Omne.Text.empty_admits_no_declared_type
#print axioms Omne.Text.growth_keeps_admitted
#print axioms Omne.Text.empty_is_bottom
#print axioms Omne.Text.stale_write_rejected
#print axioms Omne.Text.second_writer_conflicts
#print axioms Omne.Text.appends_both_land
#print axioms Omne.Text.blind_overwrite_loses
#print axioms Omne.Content.put_new
#print axioms Omne.Content.put_keeps_old
#print axioms Omne.Content.put_idempotent
#print axioms Omne.Content.put_preserves_other
#print axioms Omne.Content.missing_is_none
#print axioms Omne.Content.blind_put_changes
#print axioms Omne.Content.erased_source_loses_grounding
#print axioms Omne.Content.citation_uses_pinned_version
#print axioms Omne.Policy.immutable_rejects_overwrite
#print axioms Omne.Policy.latest_allows_overwrite
#print axioms Omne.Policy.full_needs_history
#print axioms Omne.Policy.full_with_version
#print axioms Omne.Policy.no_lineage_any_history
#print axioms Omne.Policy.legal_hold_blocks_purge
#print axioms Omne.Policy.no_hold_allows_purge
#print axioms Omne.Policy.asof_needs_retention
#print axioms Omne.Policy.asof_within_retention
#print axioms Omne.Policy.asof_beyond_retention
