# Lease recovery, capacity and spend

The checks cover two questions. Can cleanup delete a live resource or
return a permit too soon? Can a renewal or a new grant exceed its limit?
WarpSpec explores finite interleavings. Lean proves bounds for arbitrary
natural numbers and finite traces. Neither tool executes Rust.

## Reproduce the checks

Use Bash, jq and WarpSpec 0.5.0 at revision
`aae97c11862f563dbc66e7d2477f34aa0a60fef9`. Set `WARPSPEC` to the
executable. Install Lean 4.37.1 before going offline. The Lake project
uses only the standard library. Run from this directory.

```bash
set -euo pipefail
TMP_CACHE=$(mktemp -d)
trap 'rm -rf "$TMP_CACHE"' EXIT
for cfg in *.cfg; do
  case "$cfg" in
    CapacityGate*) model=CapacityGate ;;
    LeaseRecovery*) model=LeaseRecovery ;;
    *) exit 1 ;;
  esac
  rc=0
  CUDA_VISIBLE_DEVICES="" "$WARPSPEC" check --cpu --threads 2 \
    --cache-dir "$TMP_CACHE" "$model.tla" "$cfg" --json > "$TMP_CACHE/run.json" || rc=$?
  jq -c '[.cfg,.stats,.violation]' "$TMP_CACHE/run.json"
  case "$cfg" in
    *Before.cfg)
      test "$rc" = 12
      expected=$(awk '/^INVARIANT / {print $2}' "$cfg")
      jq -e --arg expected "$expected" '.violation.property == $expected' "$TMP_CACHE/run.json" ;;
    *)
      test "$rc" = 0
      jq -e '.result == "ok" and .stats.queue == 0' "$TMP_CACHE/run.json" ;;
  esac
done
(cd lean && lake clean && lake build)
```

For a repeat build, run `(cd lean && lake build)`.
Each control enables one fault and checks one invariant. The controls
are deliberate changes to the model. Only some reproduce past Rust behavior.

## CPU results

Each passing search exhausted its queue and exited with code 0. Each
control exited with code 12. The last column gives the violated property.
Times are search seconds from one two-thread run. Search order can change
how soon a counterexample appears.

| Configuration | Generated | Distinct | Depth | Seconds | Result |
| --- | ---: | ---: | ---: | ---: | --- |
| CapacityGate.cfg | 8859 | 612 | 10 | 0.031520 | Pass |
| CapacityGateNoStaleReleaseBefore.cfg | 17 | 13 | 3 | 0.000340 | NoStaleRelease |
| CapacityGatePermitSoundBefore.cfg | 55 | 32 | 4 | 0.000473 | PermitSound |
| CapacityGateSuspectCountedBefore.cfg | 9 | 7 | 3 | 0.000218 | SuspectCounted |
| CapacityGateUniqueOwnerGenBefore.cfg | 12 | 10 | 3 | 0.000240 | UniqueOwnerGen |
| CapacityGateWithinLimitBefore.cfg | 32 | 22 | 3 | 0.000342 | WithinLimit |
| LeaseRecovery.cfg | 2251892 | 212151 | 16 | 9.260788 | Pass |
| LeaseRecoveryCleanupBefore.cfg | 16062 | 4783 | 6 | 0.058554 | Cleanup |
| LeaseRecoveryNewer.cfg | 2251892 | 212151 | 16 | 9.037071 | Pass |
| LeaseRecoveryNoPrematureAbsentBefore.cfg | 779 | 347 | 4 | 0.003785 | NoPrematureAbsent |
| LeaseRecoveryPermitSoundBefore.cfg | 2484 | 979 | 5 | 0.015187 | PermitSound |
| LeaseRecoveryProtectedBefore.cfg | 19978 | 5764 | 7 | 0.091425 | Protected |
| LeaseRecoveryReleasedAbsorbingBefore.cfg | 2993 | 1182 | 5 | 0.013949 | ReleasedAbsorbing |
| LeaseRecoveryStaleGenIsolatedBefore.cfg | 626 | 290 | 4 | 0.003950 | StaleGenIsolated |
| LeaseRecoveryUnseenBefore.cfg | 3359 | 1281 | 5 | 0.013837 | NoPrematureAbsent |

### [Lease recovery](LeaseRecovery.tla)

The model starts just after the owner saves a requested slot. A create
can act before 90,000 ms even if the lease has since ended. Its reply
can be lost. The provider can hide the resource until the visibility
bound. A recorded ID and a pending request use different clocks for
negative results. A failed alarm pass leaves a retry due.

Generation 2 holds a server. In the first run, generation 1 has a disk
with the same bare ID. In the second, generation 3 has another server
with a different ID. Each sweep saves its own listing and ceiling
decision. Either sweep can finish first. The owner can release or reap
between those steps. A successful delete can lose its confirmation.
Only confirmed observations leave that sweep's set of survivors.

- **Protected** covers a live lease before 240,000 ms. The hard deadline
  is 240,500 ms. A heartbeat after the start can extend the initial
  120,000 ms deadline to the hard deadline. Fault 1 moves the tag
  threshold one millisecond early.
- **StaleGenIsolated** compares claims with the live generation's listed
  resource. Fault 2 expands a claim to every matching bare ID.
- **NoPrematureAbsent** rejects an early negative result. Fault 3 ignores
  the create deadline. Fault 7 accepts an unseen ID immediately.
- **PermitSound** requires a permit for each resource and for the busy
  generation. Fault 4 applies a deletion confirmation to every matching ID.
- **ReleasedAbsorbing** checks that the same holding stays released.
  Fault 5 permits a return to the leased state.
- **Cleanup** checks a specific recovery sequence after expiry and the
  settle window. Discard interrupted calls. Run a successful ceiling sweep
  while the owner is unreachable. No resource may remain. Run a due alarm,
  then a fresh sweep with a responding owner. No retry, holding in progress
  or permit may remain. Fault 6 skips the sweep deletes.

### [Capacity gate](CapacityGate.tla)

Four candidate permit IDs cover three owner and generation pairs. Two
IDs compete for the same pair. Requests weigh one or two units. The
model explores all orders at the gate's synchronous decision point.
A failed lookup of capacity or a rejected request adds no row.
An alarm can mark any active permit suspect when its lifetime ends.

- **WithinLimit** resets the bound to the effective limit on each grant.
  An override between one and three units sets the bound to the greater
  of the new limit and the units already held. Fault 1 allows one extra unit.
- **UniqueOwnerGen** requires a single row per pair. Fault 2 inserts on retry.
- **SuspectCounted** includes every suspect row in the sum used for
  admission. Fault 3 counts active rows alone.
- **NoStaleRelease** checks the deleted row against the supplied ID,
  owner and generation. Fault 4 accepts a partial match.
- **PermitSound** checks both the evidence and the remaining permits.
  An owner can return an unused or cleared permit. A sweep needs a
  suspect permit, a complete inventory, no survivor and an idle owner.
  Fault 5 bypasses those evidence checks.

## Lean proofs

[The axiom audit](lean/Axioms.lean) prints all 24 theorem dependencies.
A clean build produced no warnings. `preserve_bounds` and `suspect_counted`
use no axioms. The other theorems use only subsets of `propext`,
`Classical.choice` and `Quot.sound`.

| Module | Theorems | Guarantee |
| --- | --- | --- |
| [LeaseBounds](lean/LeaseBounds.lean) | `start_bounds`, `preserve_bounds`, `trace_bounds` | Start precedes or equals the last heartbeat. The heartbeat deadline stays within the fixed hard deadline, maximum duration and optional cap. |
| LeaseBounds | `live_iff`, `expiry_rejects`, `heartbeat_advances`, `renew_advances` | Both updates check identity and time, reject either expiry, preserve the hard deadline and increase the sequence. |
| LeaseBounds | `ceiling_floor` | Rounding down loses 0 to 999 ms. |
| [HoldingLifecycle](lean/HoldingLifecycle.lean) | `released_step`, `released_trace` | All eleven operations preserve release, including rejected calls. |
| HoldingLifecycle | `rank_blocks`, `rank_order` | A pending lower rank blocks confirmation by ID, unseen read and tag resolution. |
| HoldingLifecycle | `deadline_bound`, `early_empty`, `early_unseen` | The latest request bounds every pending deadline. A premature negative leaves the holding unchanged. |
| [CapacitySpendBounds](lean/CapacitySpendBounds.lean) | `retry_existing`, `existing_unchanged`, `acquire_bound` | A matching key returns a stored permit without changing any row or weight. Fresh grants fit. |
| CapacitySpendBounds | `suspect_counted`, `release_bound`, `trace_bound`, `gate_bound` | Expiry preserves weight. Release cannot increase it. Any finite sequence from an empty or bounded gate respects a fixed limit. |
| CapacitySpendBounds | `reservation_monotone`, `admission_bounds` | Adding a pending entry reserves exactly its nonnegative minimum. Admission requires a free slot and room for that charge, including equality at the cap. |

## Rust audit and regression tests

| Rule | Implementation | Deterministic checks |
| --- | --- | --- |
| Lease limits | [Policy](../../crates/cloudlease-core/src/lease.rs#L16), [start](../../crates/cloudlease-core/src/lease.rs#L123), [expiry and live check](../../crates/cloudlease-core/src/lease.rs#L197), [heartbeat and renewal](../../crates/cloudlease-core/src/lease.rs#L224), [stored fields](../../crates/cloudlease-core/src/lease.rs#L306) | [Expiry](../../crates/cloudlease-core/src/lease.rs#L357), [renewal](../../crates/cloudlease-core/src/lease.rs#L449), [clock resolution and storage](../../crates/cloudlease-core/src/lease.rs#L474) |
| Tag identity and ceiling | [Kind and rank](../../crates/cloudlease-core/src/tags.rs#L33), [rounding](../../crates/cloudlease-core/src/tags.rs#L70), [managed fields](../../crates/cloudlease-core/src/tags.rs#L153), [owner tags](../../crates/cloudlease-core/src/holding.rs#L295), [slot claims](../../crates/cloudlease-core/src/holding.rs#L568) | [Fractional deadline](../../crates/cloudlease-core/src/tags.rs#L660), [owner, slot and generation](../../crates/cloudlease-core/tests/lifecycle.rs#L434) |
| Create and lost reply | [Slots](../../crates/cloudlease-core/src/holding.rs#L40), [budget](../../crates/cloudlease-core/src/holding.rs#L93), [request and record](../../crates/cloudlease-core/src/holding.rs#L317), [save and create](../../crates/cloudlease-provider/src/owner.rs#L107), [reload after call](../../crates/cloudlease-provider/src/owner.rs#L170), [clock and poll limit](../../crates/cloudlease-provider/src/owner.rs#L296) | [Send cutoff](../../crates/cloudlease-provider/tests/owner.rs#L273), [delayed lookup](../../crates/cloudlease-provider/tests/owner.rs#L322) |
| End and retry | [Holding states](../../crates/cloudlease-core/src/holding.rs#L137), [release, revoke and expiry](../../crates/cloudlease-core/src/holding.rs#L406), [pending targets](../../crates/cloudlease-core/src/holding.rs#L583), [retry](../../crates/cloudlease-core/src/holding.rs#L497), [process due](../../crates/cloudlease-provider/src/owner.rs#L209), [alarm recovery](../../crates/cloudlease-provider/src/owner.rs#L267) | [Lost create](../../crates/cloudlease-core/tests/lifecycle.rs#L129), [retry reset](../../crates/cloudlease-core/tests/lifecycle.rs#L314), [legacy deadlines](../../crates/cloudlease-core/tests/lifecycle.rs#L350) |
| Ranked cleanup | [Targets](../../crates/cloudlease-core/src/deletes.rs#L21), [pending set and rank](../../crates/cloudlease-core/src/deletes.rs#L65), [rank guard](../../crates/cloudlease-core/src/deletes.rs#L103), [settle interval](../../crates/cloudlease-core/src/holding.rs#L178), [sent time](../../crates/cloudlease-core/src/holding.rs#L227), [confirm and resolve](../../crates/cloudlease-core/src/holding.rs#L442), [reap](../../crates/cloudlease-provider/src/reaper.rs#L38), [provider results](../../crates/cloudlease-provider/src/reaper.rs#L78) | [Rank and unseen reads](../../crates/cloudlease-core/tests/lifecycle.rs#L770), [exact settle time](../../crates/cloudlease-core/tests/lifecycle.rs#L799), [overflow](../../crates/cloudlease-core/tests/lifecycle.rs#L819), [lagging reads](../../crates/cloudlease-sim/tests/dst.rs#L294) |
| Sweep decisions | [Complete inventory](../../crates/cloudlease-core/src/sweep.rs#L86), [answer](../../crates/cloudlease-core/src/sweep.rs#L150), [plan](../../crates/cloudlease-core/src/sweep.rs#L201), [ceiling](../../crates/cloudlease-core/src/sweep.rs#L279), [unclaimed](../../crates/cloudlease-core/src/sweep.rs#L294), [owner ended](../../crates/cloudlease-core/src/sweep.rs#L319) | [Missing and failed owners](../../crates/cloudlease-core/tests/lifecycle.rs#L456), [release during sweep](../../crates/cloudlease-core/tests/lifecycle.rs#L522), [colliding claims](../../crates/cloudlease-core/tests/lifecycle.rs#L741) |
| Permit return | [Delete groups](../../crates/cloudlease-provider/src/sweep.rs#L111), [presence](../../crates/cloudlease-provider/src/sweep.rs#L183), [sweep](../../crates/cloudlease-provider/src/sweep.rs#L312), [exact survivors](../../crates/cloudlease-provider/src/sweep.rs#L378), [release rule](../../crates/cloudlease-core/src/sweep.rs#L340) | [Busy and incomplete](../../crates/cloudlease-core/tests/lifecycle.rs#L629), [shared IDs](../../crates/cloudlease-provider/tests/sweep.rs#L193), [overlapping sweeps](../../crates/cloudlease-provider/tests/sweep.rs#L241) |
| Gate decisions | [Limit](../../crates/cloudlease-core/src/capacity.rs#L39), [status](../../crates/cloudlease-core/src/capacity.rs#L78), [units](../../crates/cloudlease-core/src/capacity.rs#L113), [permit and expiry](../../crates/cloudlease-core/src/capacity.rs#L151), [acquire](../../crates/cloudlease-core/src/capacity.rs#L247), [release and proof](../../crates/cloudlease-core/src/capacity.rs#L292) | [Limit cut](../../crates/cloudlease-core/src/capacity.rs#L349), [weights](../../crates/cloudlease-core/src/capacity.rs#L421), [minimum lifetime](../../crates/cloudlease-core/src/capacity.rs#L455), [proof required](../../crates/cloudlease-core/src/capacity.rs#L480) |
| Gate storage | [Unique keys](../../crates/cloudlease-worker/src/capacity.rs#L57), [alarm and overrides](../../crates/cloudlease-worker/src/capacity.rs#L159), [acquire and release](../../crates/cloudlease-worker/src/capacity.rs#L192), [effective limit](../../crates/cloudlease-worker/src/capacity.rs#L255), [lookup, sum and insert](../../crates/cloudlease-worker/src/capacity.rs#L321), [exact delete and expiry](../../crates/cloudlease-worker/src/capacity.rs#L374) | [Simulated gate recovery](../../crates/cloudlease-sim/tests/dst.rs#L226) exercises the protocol. SQL was inspected separately. |
| Run admission | [Run](../../crates/cloudlease-machines/src/run.rs#L84), [machine states](../../crates/cloudlease-machines/src/run.rs#L303), [spend and reservations](../../crates/cloudlease-machines/src/run.rs#L361), [admission](../../crates/cloudlease-machines/src/run.rs#L420), [runtime](../../crates/cloudlease-machines/src/run.rs#L460), [confirmation](../../crates/cloudlease-machines/src/run.rs#L521) | [Runtime](../../crates/cloudlease-machines/src/run.rs#L991), [slot count](../../crates/cloudlease-machines/src/run.rs#L1104), [exact fit and overflow](../../crates/cloudlease-machines/src/run.rs#L1148), [pending charges](../../crates/cloudlease-machines/src/run.rs#L1177) |

## Assumptions and limits

- **Time.** Timestamps advance monotonically. The provider clock has a
  per-call floor. The model samples boundary times and treats the send
  time as the age of a negative result. The answer time cannot make an
  early snapshot safe. A poll must not start new work after its deadline.
  The Rust timer and clock guard the start of each poll. An in-flight
  request can still act. The tag clock starts at the later of lease end
  and the latest outstanding create deadline. The ID clock starts at
  lease end. Both require 120 seconds. A definitive absence is stronger
  than an unseen read.
- **Visibility.** A create produces at most one managed resource per
  slot. It becomes visible by the settle bound. A positive tag search
  finds the full set. Once listed, an unseen ID means gone. Providers
  keep tags stable and do not reuse a kind and ID while an old delete
  can still arrive. A late create, duplicate delivery or inconsistent
  reads across endpoints can break these assumptions. The
  [duplicate-create simulation](../../crates/cloudlease-sim/tests/dst.rs#L314)
  checks eventual removal separately.
- **Storage and calls.** Owner state is durable before a send. Reaping
  for one generation is serialized. Each sweep has a separate snapshot.
  The model combines reply processing, delete outcomes and permit return
  into one finish step. A failed list makes no progress. Failed deletes
  and lost confirmations retain the survivor. An unreachable owner
  protects resources below the ceiling. A missing owner that answers
  with no holdings claims nothing. The ended flag classifies alerts only.
  A nonempty legacy reply of bare IDs fails to decode as exact claims,
  so that call counts as a failed owner reply.
- **Recovery.** The check is bounded safety. The model permits outages
  and retries of arbitrary length before the recovery sequence. It does
  not force time to advance, prove fairness, or bound production cleanup
  latency. The sequence assumes valid ceiling tags, an expired holding,
  a working provider, an alarm opportunity and eventual owner and gate
  responses. The model omits backoff durations and individual HTTP calls.
- **Capacity.** Gate reads and writes are synchronous through insertion,
  before the first alarm await. Release requires the full permit key.
  The gate trusts the caller's absence statement. It does not inspect
  the provider. The recovery model starts with suspect permits. The gate
  model separately explores expiry and incomplete inventory. It treats
  busy as the ability to create or retain resources. A definitive
  [stock refusal](../../crates/cloudlease-machines/src/run.rs#L219) can
  therefore return an unused permit during local cleanup. Permit IDs
  must be fresh for outstanding calls. No model covers a forged proof,
  a lost storage write or a caller that starts work after returning a permit.
- **Proof scope.** Lease proofs start with a valid policy and successful
  construction. Stored lease checks enforce timestamp ordering and
  deadline ordering only. They cannot recover the original policy.
  Rust also rejects unrepresentable additions and sequence overflow.
  In the holding proof, heartbeat and renewal preserve lifecycle state.
  It abstracts lease credentials, retry times and release metadata.
  Delete rank applies to a holding's pending targets. Sweep sorting
  applies within each deletion group. Neither gives a global order
  across independent sweeps.
- **Spend.** Charges are nonnegative inputs at one instant. Pending
  creates reserve a minimum, released machines retain accrued charges,
  and stock refusals add nothing. The proof covers admission under a
  fixed price and cap. It excludes billing formulas, runtime forecasts,
  changes while waiting for the gate, and the final invoice. Rust checks
  the run again after the gate replies. Reservation additions reject
  overflow. Billing and accrued totals still use bounded arithmetic.
