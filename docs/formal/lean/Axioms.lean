import LeaseBounds
import HoldingLifecycle
import CapacitySpendBounds

#print axioms LeaseBounds.start_bounds
#print axioms LeaseBounds.live_iff
#print axioms LeaseBounds.heartbeat_advances
#print axioms LeaseBounds.renew_advances
#print axioms LeaseBounds.expiry_rejects
#print axioms LeaseBounds.preserve_bounds
#print axioms LeaseBounds.trace_bounds
#print axioms LeaseBounds.ceiling_floor

#print axioms HoldingLifecycle.released_step
#print axioms HoldingLifecycle.released_trace
#print axioms HoldingLifecycle.rank_blocks
#print axioms HoldingLifecycle.rank_order
#print axioms HoldingLifecycle.early_empty
#print axioms HoldingLifecycle.early_unseen
#print axioms HoldingLifecycle.deadline_bound

#print axioms CapacitySpendBounds.existing_unchanged
#print axioms CapacitySpendBounds.retry_existing
#print axioms CapacitySpendBounds.acquire_bound
#print axioms CapacitySpendBounds.suspect_counted
#print axioms CapacitySpendBounds.release_bound
#print axioms CapacitySpendBounds.trace_bound
#print axioms CapacitySpendBounds.gate_bound
#print axioms CapacitySpendBounds.reservation_monotone
#print axioms CapacitySpendBounds.admission_bounds
