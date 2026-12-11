//! The invariants checked after every step, and the ones a drained world must meet
//!
//! Each run object is judged by what its handlers read: the durable tables plus writes not
//! yet flushed. A reset rolls that back to the durable tables, which the checks then judge.

use std::collections::{BTreeMap, BTreeSet};

use cloudlease_core::{
    alarm::FAILED_ALARM_RETRY,
    capacity::{Permit, PermitKey},
    holding::HoldingState,
    ids::{Generation, OwnerId, PermitId},
    lease::Lease,
    time::UnixMillis,
};

use cloudlease_machines::{
    object::PENDING_EXPIRY,
    run::Admission,
    spot::{AwsSpot, SpotBill, SpotPricing},
};

use crate::world::{Health, World, elapsed, mins, ms};

/// How long a lease may stay leased past its expiry, the wall time a Durable Object alarm
/// handler may run
///
/// Alarms never overlap, so a lease that expires while a pass is busy with a slow provider
/// waits for that pass to finish; no pass may take longer than this.
pub const MAX_EXPIRY_LAG: u64 = mins(15);

/// How long a twin a create delivered twice may live in healthy weather once no holding
/// claims it, which the sweep bounds: it runs every five minutes, lists a resource within 85
/// seconds and deletes what no holding claims, though a call it needs may still fail now and
/// then
///
/// A slot whose create answer was lost claims every resource of its kind until the lease
/// ends, and an outage stops the sweep, so the time counts from the latest of the twin's
/// create, the last time its holding claimed it and the weather's last turn to healthy.
pub const MAX_TWIN_LIFE: u64 = mins(20);

/// Checks the invariants that hold after every step
pub(crate) fn step(world: &World) -> Result<(), String> {
    if let Some(breach) = world.violations.first() {
        return Err(breach.clone());
    }
    permits(world)?;
    resources(world)?;
    alarms(world)
}

/// The gate never counts more than its limit or two permits for one generation
fn permits(world: &World) -> Result<(), String> {
    let held = world.gate.held_units();
    if held > u64::from(world.gate.limit.get()) {
        return Err(format!(
            "the gate holds {held} units over its limit of {}",
            world.gate.limit.get()
        ));
    }
    let mut keys = BTreeSet::new();
    for permit in world.gate.permits.values() {
        if !keys.insert(permit.key()) {
            return Err(format!(
                "two permits are held for {}/{}",
                permit.owner_id, permit.generation
            ));
        }
    }

    // each permit an owner still holds is its own, and no other owner holds it too
    let mut holders: BTreeMap<&PermitId, (&OwnerId, Generation)> = BTreeMap::new();
    for (owner, state) in &world.objects {
        for (generation, record) in &state.memory.records {
            let Some(admitted) = record.admitted() else {
                continue;
            };
            if admitted.permit_returned {
                continue;
            }
            if let Some((other, other_generation)) =
                holders.insert(&admitted.permit, (owner, *generation))
            {
                return Err(format!(
                    "{} is held by both {other}/{other_generation} and {owner}/{generation}",
                    admitted.permit
                ));
            }
            if let Some(permit) = world.gate.permits.get(&admitted.permit)
                && (permit.owner_id != *owner || permit.generation != *generation)
            {
                return Err(format!(
                    "{owner}/{generation} holds {}, which the gate counts for {}/{}",
                    admitted.permit, permit.owner_id, permit.generation
                ));
            }
        }
    }

    Ok(())
}

/// Every billed resource is counted by its own admitted machine's permit at the run's units,
/// no machine bills for two, and no resource outlives its released holding
fn resources(world: &World) -> Result<(), String> {
    let permits: BTreeMap<PermitKey, &Permit> = world
        .gate
        .permits
        .values()
        .map(|permit| (permit.key(), permit))
        .collect();
    let mut billed = BTreeMap::new();
    for (id, resource) in world.cloud.live(world.now) {
        let tags = &resource.tags;
        // no holding records a twin, so only the sweep removes it, within a bound
        if let Some(twin) = world.cloud.twins.get(id) {
            let since = twin.made.max(twin.claimed_at).max(world.healthy_since);
            if world.health == Health::Healthy && world.now > since + MAX_TWIN_LIFE {
                return Err(format!(
                    "{:?} {id}, a twin of {}/{} made at {}, is still there {} minutes after \
                     the later of its holding last claiming it and the weather turning healthy",
                    tags.kind,
                    tags.owner,
                    tags.generation,
                    elapsed(twin.made),
                    (world.now - since) / mins(1)
                ));
            }
            continue;
        }
        let key = PermitKey {
            owner_id: tags.owner.clone(),
            generation: tags.generation,
        };
        if tags.kind.is_billed() {
            let Some(permit) = permits.get(&key) else {
                return Err(format!(
                    "billed {:?} {id} of {}/{} runs with no permit counting it",
                    tags.kind, tags.owner, tags.generation
                ));
            };
            let state = world.objects.get(&tags.owner);
            // the machine is admitted, its permit stored, before any create is sent
            let Some(admitted) = state
                .and_then(|state| state.memory.records.get(&tags.generation))
                .and_then(|record| record.admitted())
            else {
                return Err(format!(
                    "billed {:?} {id} of {}/{} runs with no admitted machine record",
                    tags.kind, tags.owner, tags.generation
                ));
            };
            if admitted.permit != permit.permit_id {
                return Err(format!(
                    "billed {:?} {id} of {}/{} is counted by {}, but its machine holds {}",
                    tags.kind, tags.owner, tags.generation, permit.permit_id, admitted.permit
                ));
            }
            let Some(run) = state.and_then(|state| state.memory.run.as_ref()) else {
                return Err(format!(
                    "billed {:?} {id} of {}/{} runs with no run record",
                    tags.kind, tags.owner, tags.generation
                ));
            };
            if permit.units != run.gate_units {
                return Err(format!(
                    "billed {:?} {id} of {}/{} is counted by {} at {} units, not the run's {}",
                    tags.kind,
                    tags.owner,
                    tags.generation,
                    permit.permit_id,
                    permit.units.get(),
                    run.gate_units.get()
                ));
            }
            // a machine is one billed server, whatever its kind
            if let Some(other) = billed.insert(key, id) {
                return Err(format!(
                    "billed {:?} {id} and {other} both belong to {}/{}, which one permit counts",
                    tags.kind, tags.owner, tags.generation
                ));
            }
        }
        let released = world
            .objects
            .get(&tags.owner)
            .and_then(|state| state.memory.holdings.get(&tags.generation))
            .and_then(|holding| match holding.state() {
                HoldingState::Released { at, .. } => Some(*at),
                _ => None,
            });
        if let Some(released) = released {
            return Err(format!(
                "{:?} {id} still exists, but {}/{} was released at {}",
                tags.kind,
                tags.owner,
                tags.generation,
                elapsed(released.as_millis())
            ));
        }
    }

    Ok(())
}

/// Every owner with work pending has an alarm in time, and no expired lease survives
fn alarms(world: &World) -> Result<(), String> {
    let now = world.now;
    for (owner, state) in &world.objects {
        let alarm = state.memory.alarm;
        for holding in state.memory.holdings.values() {
            let generation = holding.generation();
            if let Some(lease) = holding.lease()
                && expired_by(lease, now.saturating_sub(MAX_EXPIRY_LAG))
            {
                return Err(format!(
                    "{owner}/{generation} is still leased {} after it expired",
                    span(now, lease.next_deadline())
                ));
            }
            // a running pass re-arms when it finishes
            if state.alarm_running {
                continue;
            }
            // the deadline comes from the stored lease or retry, not from Holding::wake, so a
            // wrong wake fails here; a holding due while a pass was busy, or whose pass failed
            // or was reset, is due again within the retry delay
            let (what, due) = match holding.state() {
                HoldingState::Leased { lease, .. } => {
                    ("expires", lease.next_deadline().as_millis().max(now))
                }
                HoldingState::Releasing {
                    retry: Some(retry), ..
                } => ("retries its release", retry.at.as_millis().max(now)),
                HoldingState::Releasing { retry: None, .. } => ("is releasing", now),
                HoldingState::Released { .. } => continue,
            };
            if alarm.is_none_or(|alarm| alarm > due + ms(FAILED_ALARM_RETRY)) {
                return Err(format!(
                    "{owner}/{generation} {what} at {} but the alarm is {}",
                    elapsed(due),
                    alarm_text(alarm)
                ));
            }
        }
        if state.alarm_running {
            continue;
        }
        // a pending create's slot is freed by the alarm that finds it stale
        for (generation, record) in &state.memory.records {
            if let Admission::Pending { since } = record.admission {
                let due = ms(PENDING_EXPIRY)
                    .saturating_add(since.as_millis())
                    .max(now);
                if alarm.is_none_or(|alarm| alarm > due + ms(FAILED_ALARM_RETRY)) {
                    return Err(format!(
                        "{owner}/{generation} is pending until {} but the alarm is {}",
                        elapsed(due),
                        alarm_text(alarm)
                    ));
                }
            }
        }
        if alarm.is_some() {
            continue;
        }
        for (generation, record) in &state.memory.records {
            let waiting = match &record.admission {
                Admission::Pending { .. } => true,
                Admission::Admitted(admitted) => {
                    let holding = state.memory.holdings.get(generation);
                    let gone = holding.is_none_or(|h| h.is_released());
                    // a gone Spot machine's price history read retries on the alarm
                    let unpriced = gone
                        && !admitted.out_of_stock
                        && admitted
                            .aws_spot
                            .as_deref()
                            .is_some_and(AwsSpot::awaits_finalizing);
                    unpriced || (!admitted.permit_returned && (admitted.out_of_stock || gone))
                }
            };
            if waiting {
                return Err(format!(
                    "{owner}/{generation} waits on its record with no alarm set"
                ));
            }
        }
    }

    Ok(())
}

/// Checks that the alarm pass `owner` started at `started` ended every lease expired by
/// then before its first provider or gate call
pub(crate) fn expired_first(world: &World, owner: &OwnerId, started: u64) -> Result<(), String> {
    if let Some(state) = world.objects.get(owner) {
        for holding in state.memory.holdings.values() {
            if holding
                .lease()
                .is_some_and(|lease| expired_by(lease, started))
            {
                return Err(format!(
                    "{owner}/{} expired by {} but the alarm pass reached a provider call first",
                    holding.generation(),
                    elapsed(started)
                ));
            }
        }
    }

    Ok(())
}

/// Checks a world after the drain: nothing in flight that may still take a permit or create
/// a resource, nothing left in the cloud, every holding released, and every permit back
pub(crate) fn drained<'a>(
    world: &'a World,
    acquiring_tasks: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let acquiring: Vec<&str> = acquiring_tasks.chain(world.acquiring_ops()).collect();
    if !acquiring.is_empty() {
        return Err(format!(
            "still acquiring when the drain ended, so a permit or resource may follow: {}",
            acquiring.join(", ")
        ));
    }
    let live: Vec<String> = world
        .cloud
        .live(world.now)
        .map(|(id, resource)| {
            format!(
                "{:?} {id} of {}/{}",
                resource.tags.kind, resource.tags.owner, resource.tags.generation
            )
        })
        .collect();
    if !live.is_empty() {
        return Err(format!("resources leaked: {}", live.join(", ")));
    }
    for (owner, state) in &world.objects {
        // a pending create whose gate call failed holds a run slot until an alarm drops it
        if let Some((generation, _)) = state
            .memory
            .records
            .iter()
            .find(|(_, record)| matches!(record.admission, Admission::Pending { .. }))
        {
            return Err(format!("{owner}/{generation} is still pending"));
        }
        for holding in state.memory.holdings.values() {
            if !holding.is_released() {
                return Err(format!(
                    "{owner}/{} never finished releasing",
                    holding.generation()
                ));
            }
        }
        actual_within_ceiling(owner, &state.memory)?;
    }
    let held: Vec<String> = world
        .gate
        .permits
        .values()
        .map(|permit| {
            format!(
                "{} of {}/{}",
                permit.permit_id, permit.owner_id, permit.generation
            )
        })
        .collect();
    if !held.is_empty() {
        return Err(format!("permits never returned: {}", held.join(", ")));
    }

    Ok(())
}

/// Whether a lease has ended by `time`, judged from its deadlines rather than by
/// [`Lease::expiry`], so a wrong expiry rule in the core cannot hide its own breach
fn expired_by(lease: &Lease, time: u64) -> bool {
    time >= lease.heartbeat_due_at().as_millis() || time >= lease.hard_deadline().as_millis()
}

fn span(now: u64, since: UnixMillis) -> String {
    format!("{}s", now.saturating_sub(since.as_millis()) / 1_000)
}

fn alarm_text(alarm: Option<u64>) -> String {
    alarm.map_or_else(|| "unset".to_owned(), elapsed)
}

/// Checks that no exactly priced Spot machine cost more than the ceiling its run's caps
/// counted for it, give or take the two roundings up the actual cost makes
fn actual_within_ceiling(owner: &OwnerId, tables: &crate::store::Tables) -> Result<(), String> {
    let Some(run) = &tables.run else {
        return Ok(());
    };
    for (generation, record) in &tables.records {
        let Some(admitted) = record.admitted() else {
            continue;
        };
        let gone_at = match tables.holdings.get(generation).map(|h| h.state()) {
            Some(HoldingState::Released { at, .. }) => *at,
            _ => continue,
        };
        let finalized = admitted
            .aws_spot
            .as_ref()
            .is_some_and(|spot| matches!(spot.pricing, SpotPricing::Finalized { .. }));
        let Some(bill) = SpotBill::of(admitted, Some(gone_at)).filter(|_| finalized) else {
            continue;
        };
        let actual = bill.cost(gone_at).map_or(0, |cost| cost.amount().micros());
        let ceiling = run
            .billing
            .billed(run.price_per_hour, admitted.created_at, gone_at)
            .micros();
        if actual > ceiling + 2 {
            return Err(format!(
                "{owner}/{generation} actually cost {actual} micro-dollars, over its ceiling \
                 of {ceiling}"
            ));
        }
    }

    Ok(())
}
