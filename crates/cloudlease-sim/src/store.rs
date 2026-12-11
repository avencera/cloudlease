//! A run object's storage and alarm in memory, shaped like a Durable Object's
//!
//! Writes land in memory at once, where every handler of the object reads them, and reach
//! durable storage in write-behind batches. A batch commits the writes made before it
//! started, all or none; writes made while it is in flight wait for the next one. As with
//! Cloudflare's output gate, nothing the object sends leaves before the writes made ahead of
//! it are committed: every outbound call and every handler's answer waits on
//! [`output_gate`] first, sharing a batch already in flight that covers its writes. A reset
//! (an eviction, a deploy or a failed batch) drops the object's running handlers and every
//! uncommitted write, including an alarm change.
//!
//! An alarm fires only once committed. An alarm handler interrupted by a reset runs again,
//! unless it had committed an alarm change of its own: a set alarm then stands instead of
//! the retry, and a deleted one leaves none, as Cloudflare may skip the retry. So the object
//! must not delete its alarm while work is pending.
//!
//! Faults, all by seed:
//!
//! - a write or alarm change fails: it returns an error and resets the object, as a storage
//!   failure breaks a Durable Object's output gate
//! - a batch fails to commit, which resets the object
//! - the alarm fires late, early (an alarm since moved later still fires at its old time) or
//!   twice (a fire that completed is delivered again)

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use cloudlease_core::{
    alarm::Alarm, holding::Holding, ids::Generation, ids::OwnerId, time::UnixMillis,
};
use cloudlease_machines::{
    ids::RequestId,
    object::Storage,
    provider::MachineKind,
    run::{MachineRecord, RunRecord},
};

use crate::{
    Sabotage,
    world::{Sim, World, at, call, secs},
};

/// One copy of a run object's tables and alarm
#[derive(Clone, Debug, Default)]
pub(crate) struct Tables {
    pub(crate) run: Option<RunRecord>,
    pub(crate) last_generation: u64,
    pub(crate) records: BTreeMap<Generation, MachineRecord>,
    pub(crate) holdings: BTreeMap<Generation, Holding<MachineKind>>,
    pub(crate) alarm: Option<u64>,
    /// Bumped by every alarm set or delete, so a batch overwrites the committed alarm only
    /// when it changed it, and never brings back an alarm whose handler already started
    pub(crate) alarm_version: u64,
    /// The alarm handler run, counted by [`ObjectState::alarm_runs`], that made the last
    /// alarm change, if a handler made it
    pub(crate) alarm_changed_by: Option<u64>,
}

/// A batch of writes on its way to durable storage
#[derive(Clone, Copy, Debug)]
pub(crate) struct Flushing {
    /// When it commits or fails
    done_at: u64,
}

/// One run object in the world
#[derive(Debug, Default)]
pub(crate) struct ObjectState {
    /// What survives a reset
    pub(crate) durable: Tables,
    /// What handlers read and write: the durable tables plus every write not yet committed
    pub(crate) memory: Tables,
    /// Writes applied to memory, counted across resets
    pub(crate) written: u64,
    /// The last write the durable tables hold
    pub(crate) committed: u64,
    /// The batch in flight, if any
    pub(crate) flushing: Option<Flushing>,
    /// Bumped by every reset, so a batch started before one never lands after it
    pub(crate) epoch: u64,
    /// Whether an alarm handler is running; Cloudflare never runs two at once
    pub(crate) alarm_running: bool,
    /// Alarm handlers started so far
    pub(crate) alarm_runs: u64,
    /// Fires that do not consume the set alarm: an early fire of an alarm since moved later,
    /// and a completed fire delivered again
    pub(crate) extra_fires: BTreeSet<u64>,
    /// A delivery held back past the set alarm
    pub(crate) late_until: Option<u64>,
    /// Failed alarm handlers in a row, which Cloudflare retries with backoff
    pub(crate) alarm_failures: u32,
    /// A write failed and the reset it causes is pending, so no further write lands and
    /// nothing more is committed
    pub(crate) broken: bool,
}

impl ObjectState {
    /// Whether memory holds writes the durable tables lack
    pub(crate) const fn dirty(&self) -> bool {
        self.written > self.committed
    }

    /// Commits a batch's snapshot of the tables, which hold every write up to `upto`
    fn commit(&mut self, mut snapshot: Tables, upto: u64) {
        // a batch that did not change the alarm keeps the committed one, which a handler
        // start may have used up since the snapshot
        if snapshot.alarm_version == self.durable.alarm_version {
            snapshot.alarm = self.durable.alarm;
            snapshot.alarm_changed_by = self.durable.alarm_changed_by;
        }
        self.durable = snapshot;
        self.committed = self.committed.max(upto);
    }

    /// When the next alarm handler starts, whatever starts it
    pub(crate) fn next_fire(&self, now: u64) -> Option<u64> {
        if self.alarm_running {
            return None;
        }
        // Cloudflare fires the alarm storage holds, not one still on its way there
        let set = self
            .durable
            .alarm
            .map(|alarm| alarm.max(self.late_until.unwrap_or(0)));

        set.into_iter()
            .chain(self.extra_fires.first().copied())
            .min()
            .map(|fire| fire.max(now))
    }
}

/// A failed write, as a SQLite exception or a failed `setAlarm` reports it
#[derive(Debug)]
pub(crate) struct WriteFailed(&'static str);

impl fmt::Display for WriteFailed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "sim: {} failed", self.0)
    }
}

impl std::error::Error for WriteFailed {}

impl World {
    pub(crate) fn object(&mut self, owner: &OwnerId) -> &mut ObjectState {
        self.objects.get_mut(owner).expect("the run object exists")
    }

    /// Applies a write to an object's memory, unless the seed fails it
    fn write<R>(
        &mut self,
        owner: &OwnerId,
        what: &'static str,
        change: impl FnOnce(&mut Tables) -> R,
    ) -> Result<R, WriteFailed> {
        if self.object(owner).broken {
            return Err(WriteFailed(what));
        }
        if self.storage_faults && self.rng.chance(1) {
            self.stats.failed_writes += 1;
            self.log(format!("{owner}: {what} failed"));
            self.object(owner).broken = true;
            self.resets.push(owner.clone());
            return Err(WriteFailed(what));
        }
        let state = self.object(owner);
        state.written += 1;

        Ok(change(&mut state.memory))
    }

    /// Resets an object: its uncommitted writes are lost and an interrupted alarm runs again,
    /// unless it had committed a delete of the alarm
    ///
    /// The driver cancels the object's handlers.
    pub(crate) fn reset_object(&mut self, owner: &OwnerId) {
        self.gcp_clients.remove(&Some(owner.clone()));
        let now = self.now;
        let state = self.object(owner);
        let lost = state.dirty();
        state.memory = state.durable.clone();
        state.committed = state.written;
        state.flushing = None;
        state.broken = false;
        state.epoch += 1;
        state.late_until = None;
        state.extra_fires.clear();
        let interrupted = std::mem::take(&mut state.alarm_running);
        // an alarm change the handler committed stands instead of the retry
        let changed = state.durable.alarm_changed_by == Some(state.alarm_runs);
        if interrupted && changed {
            self.stats.unretried_alarms += 1;
        } else if interrupted {
            // Cloudflare retries an interrupted alarm, first after two seconds
            let retry = now + secs(2);
            for tables in [&mut state.memory, &mut state.durable] {
                tables.alarm = Some(tables.alarm.map_or(retry, |alarm| alarm.min(retry)));
            }
        }
        self.stats.resets += 1;
        if lost {
            self.stats.lost_writes += 1;
        }
    }
}

/// Waits until every write the object made so far is durable, as Cloudflare holds an
/// object's outbound messages until then
///
/// A batch already in flight that holds those writes is waited on rather than started
/// again; otherwise a new batch takes a snapshot of memory now. A batch that fails resets
/// the object, so the caller never runs on: the driver cancels every handler of a reset
/// object before polling again. A caller outside the object, such as the sweep asking it,
/// waits for a pending reset and then reads what survived it.
pub(crate) async fn output_gate(sim: &Sim, owner: &OwnerId) {
    let target = sim.borrow_mut().object(owner).written;
    loop {
        let (state, now) = {
            let mut world = sim.borrow_mut();
            let now = world.now;
            let state = world.object(owner);
            (
                (state.broken, state.committed, state.flushing, state.epoch),
                now,
            )
        };
        match state {
            (true, ..) => {
                call(sim, 1, format!("wait for {owner} to reset"), |_| ()).await;
            }
            (false, committed, ..) if committed >= target => return,
            // a batch in flight commits or fails before the next one starts
            (false, _, Some(flushing), _) => {
                call(
                    sim,
                    flushing.done_at.saturating_sub(now),
                    format!("wait for {owner}'s batch"),
                    |_| (),
                )
                .await;
            }
            (false, _, None, epoch) => flush(sim, owner, epoch).await,
        }
    }
}

/// Commits a snapshot of the object's writes so far, or resets it when the seed fails the
/// batch
async fn flush(sim: &Sim, owner: &OwnerId, epoch: u64) {
    let (delay, snapshot, upto) = {
        let mut world = sim.borrow_mut();
        let delay = world.rng.range(1, 30);
        let now = world.now;
        let state = world.object(owner);
        let upto = state.written;
        state.flushing = Some(Flushing {
            done_at: now + delay,
        });
        (delay, state.memory.clone(), upto)
    };
    let owner = owner.clone();

    call(sim, delay, format!("flush {owner}"), move |world| {
        if world.object(&owner).epoch != epoch {
            return;
        }
        world.object(&owner).flushing = None;
        if world.storage_faults && world.rng.chance(5) {
            world.log(format!("{owner}: flush failed"));
            world.stats.failed_flushes += 1;
            world.object(&owner).broken = true;
            world.resets.push(owner);
            return;
        }
        world.object(&owner).commit(snapshot, upto);
    })
    .await;
}

/// A run object's storage as its handlers see it
pub(crate) struct SimStorage {
    pub(crate) sim: Sim,
    pub(crate) owner: OwnerId,
}

impl SimStorage {
    fn read<R>(&self, read: impl FnOnce(&Tables) -> R) -> Result<R, WriteFailed> {
        let mut world = self.sim.borrow_mut();

        Ok(read(&world.object(&self.owner).memory))
    }

    fn write<R>(
        &self,
        what: &'static str,
        change: impl FnOnce(&mut Tables) -> R,
    ) -> Result<R, WriteFailed> {
        self.sim.borrow_mut().write(&self.owner, what, change)
    }
}

impl Storage for SimStorage {
    type Error = WriteFailed;

    fn run(&self) -> Result<Option<RunRecord>, WriteFailed> {
        self.read(|tables| tables.run.clone())
    }

    fn put_run(&self, run: &RunRecord) -> Result<(), WriteFailed> {
        self.write("run write", |tables| tables.run = Some(run.clone()))
    }

    fn records(&self) -> Result<Vec<MachineRecord>, WriteFailed> {
        self.read(|tables| tables.records.values().cloned().collect())
    }

    fn record(&self, generation: Generation) -> Result<Option<MachineRecord>, WriteFailed> {
        self.read(|tables| tables.records.get(&generation).cloned())
    }

    fn by_request(&self, request_id: RequestId) -> Result<Option<MachineRecord>, WriteFailed> {
        self.read(|tables| {
            tables
                .records
                .values()
                .find(|record| record.request_id == request_id)
                .cloned()
        })
    }

    fn put_record(&self, record: &MachineRecord) -> Result<(), WriteFailed> {
        self.write("record write", |tables| {
            // the request ID is unique, as the SQLite table's constraint keeps it
            assert!(
                tables.records.values().all(|other| {
                    other.generation == record.generation || other.request_id != record.request_id
                }),
                "two records share request {}",
                record.request_id
            );
            tables.records.insert(record.generation, record.clone());
        })
    }

    fn delete_record(&self, generation: Generation) -> Result<(), WriteFailed> {
        self.write("record delete", |tables| {
            tables.records.remove(&generation);
        })
    }

    fn next_generation(&self) -> Result<Generation, WriteFailed> {
        self.write("generation counter", |tables| {
            // the counter lives on the run row, so it only counts once the run exists
            tables.last_generation += 1;
            Generation::new(tables.last_generation).expect("generations stay in range")
        })
    }

    fn holding(&self, generation: Generation) -> Result<Option<Holding<MachineKind>>, WriteFailed> {
        self.read(|tables| tables.holdings.get(&generation).cloned())
    }

    fn holdings(&self) -> Result<Vec<Holding<MachineKind>>, WriteFailed> {
        self.read(|tables| tables.holdings.values().cloned().collect())
    }

    fn put_holding(
        &self,
        holding: &Holding<MachineKind>,
        _now: UnixMillis,
    ) -> Result<(), WriteFailed> {
        self.write("holding write", |tables| {
            tables
                .holdings
                .insert(holding.generation(), holding.clone());
        })
    }
}

/// A run object's alarm, read and written like its storage
pub(crate) struct SimAlarm {
    pub(crate) sim: Sim,
    pub(crate) owner: OwnerId,
    pub(crate) sabotage: Option<Sabotage>,
}

impl Alarm for SimAlarm {
    type Error = WriteFailed;

    async fn get(&self) -> Result<Option<UnixMillis>, WriteFailed> {
        let mut world = self.sim.borrow_mut();

        Ok(world.object(&self.owner).memory.alarm.map(at))
    }

    async fn set(&self, alarm: UnixMillis) -> Result<(), WriteFailed> {
        let mut world = self.sim.borrow_mut();
        let now = world.now;
        let early = world.alarm_faults && world.rng.chance(50);
        let owner = self.owner.clone();
        let current = world.object(&owner).memory.alarm;
        if self.sabotage == Some(Sabotage::AlarmNeverEarlier)
            && current.is_some_and(|current| alarm.as_millis() < current)
        {
            return Ok(());
        }
        let state = world.object(&owner);
        let handler = state.alarm_running.then_some(state.alarm_runs);
        let previous = world.write(&owner, "alarm set", |tables| {
            tables.alarm_version += 1;
            tables.alarm_changed_by = handler;
            tables.alarm.replace(alarm.as_millis())
        })?;
        // an alarm moved later may still fire once at its old time
        if early
            && let Some(previous) = previous
            && previous > now
            && previous < alarm.as_millis()
        {
            world.stats.early_alarms += 1;
            world.object(&owner).extra_fires.insert(previous);
        }

        Ok(())
    }

    async fn delete(&self) -> Result<(), WriteFailed> {
        let owner = self.owner.clone();
        let mut world = self.sim.borrow_mut();
        let state = world.object(&owner);
        let handler = state.alarm_running.then_some(state.alarm_runs);
        world.write(&owner, "alarm delete", |tables| {
            tables.alarm = None;
            tables.alarm_version += 1;
            tables.alarm_changed_by = handler;
        })
    }
}
