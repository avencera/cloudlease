//! The invariants checked after every step, and the ones a drained world must meet

use std::collections::{BTreeMap, BTreeSet};

use cloudlease_core::{
    alarm::FAILED_ALARM_RETRY,
    capacity::PermitKey,
    holding::HoldingState,
    ids::{Generation, OwnerId, PermitId},
    lease::Lease,
    time::UnixMillis,
};

use crate::{
    owner::Record,
    world::{World, elapsed, mins, ms},
};

/// How long a lease may stay leased past its expiry, the wall time a Durable Object alarm
/// handler may run
///
/// Alarms never overlap, so a lease that expires while a pass is busy with a slow provider
/// waits for that pass to finish; no pass may take longer than this.
pub const MAX_EXPIRY_LAG: u64 = mins(15);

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
    for (owner, state) in &world.owners {
        for (generation, record) in &state.records {
            let Record::Admitted(admitted) = record else {
                continue;
            };
            if admitted.returned {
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

/// Every billed resource is counted by a permit, and none outlives its released holding
fn resources(world: &World) -> Result<(), String> {
    let keys: BTreeSet<PermitKey> = world
        .gate
        .permits
        .values()
        .map(|permit| permit.key())
        .collect();
    for (id, resource) in world.cloud.live(world.now) {
        let tags = &resource.tags;
        let key = PermitKey {
            owner_id: tags.owner.clone(),
            generation: tags.generation,
        };
        if tags.kind.is_billed() && !keys.contains(&key) {
            return Err(format!(
                "billed {:?} {id} of {}/{} runs with no permit counting it",
                tags.kind, tags.owner, tags.generation
            ));
        }
        let released = world
            .owners
            .get(&tags.owner)
            .and_then(|state| state.holdings.get(&tags.generation))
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
    for (owner, state) in &world.owners {
        for holding in state.holdings.values() {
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
            if state
                .alarm
                .is_none_or(|alarm| alarm > due + ms(FAILED_ALARM_RETRY))
            {
                return Err(format!(
                    "{owner}/{generation} {what} at {} but the alarm is {}",
                    elapsed(due),
                    alarm_text(state.alarm)
                ));
            }
        }
        if state.alarm_running || state.alarm.is_some() {
            continue;
        }
        for (generation, record) in &state.records {
            let waiting = match record {
                Record::Pending { .. } => true,
                Record::Admitted(admitted) => admitted.permit_due(state.holdings.get(generation)),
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
    if let Some(state) = world.owners.get(owner) {
        for holding in state.holdings.values() {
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
    for (owner, state) in &world.owners {
        for holding in state.holdings.values() {
            if !holding.is_released() {
                return Err(format!(
                    "{owner}/{} never finished releasing",
                    holding.generation()
                ));
            }
        }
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
