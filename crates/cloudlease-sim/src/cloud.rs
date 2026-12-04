//! The fake cloud every provider's fake API serves from: resources with delayed visibility,
//! slow deletion, stock outages and Spot-like reclaims
//!
//! The cloud stays inside the provider contract cloudlease relies on:
//!
//! - a create that acts does so before its request times out
//! - a stock refusal acts on nothing
//! - tag searches and inventories see a resource only after a visibility delay of at most
//!   [`MAX_LIST_LAG`], and answer from a snapshot taken any time while the request was in
//!   flight
//! - reads and deletes by ID are consistent, unless [`Faults::id_read_lag`] is on, when EC2's
//!   reads miss a new instance for up to 20 seconds
//! - a deleted resource disappears later, and a Spot-like reclaim removes a running server at
//!   any time
//!
//! [`Faults::id_read_lag`]: crate::Faults::id_read_lag

use std::collections::BTreeMap;

use cloudlease_core::{
    ids::{ResourceId, TagPrefix},
    tags::{ManagedTags, TagScheme},
};
use cloudlease_machines::provider::MachineKind;
use serde_json::Value;

use crate::world::{World, secs};

/// The longest a new resource stays out of tag searches and inventories
///
/// A property of the providers modeled, set apart from
/// [`TAG_SEARCH_SETTLE`](cloudlease_core::holding::TAG_SEARCH_SETTLE) so that a
/// settle window too short to cover a create's latest action plus this lag can fail a run
/// instead of shrinking the lag with it.
pub(crate) const MAX_LIST_LAG: u64 = secs(85);

/// The longest EC2's reads by ID miss a new instance when [`Faults::id_read_lag`] is on
///
/// [`Faults::id_read_lag`]: crate::Faults::id_read_lag
pub(crate) const MAX_READ_LAG: u64 = secs(20);

/// The tag prefix of the simulated app
pub(crate) const TAG_PREFIX: &str = "sim";

/// The simulated app's tag scheme, which every adapter applies and every fake API reads
pub(crate) fn scheme() -> TagScheme {
    TagScheme::new(TagPrefix::parse(TAG_PREFIX).expect("a valid tag prefix"))
}

/// One resource at one provider, kept after it is gone so a late snapshot can still be
/// answered
pub(crate) struct Resource {
    /// The cloudlease tags the adapter applied, as the fake API classified them
    pub(crate) tags: ManagedTags<MachineKind>,
    /// What the fake API stores and renders back, in its provider's shape
    pub(crate) wire: Value,
    /// When reads by ID first see it
    pub(crate) readable_at: u64,
    /// When tag searches and inventories first see it
    pub(crate) visible_at: u64,
    /// When it stops existing
    pub(crate) gone_at: Option<u64>,
}

impl Resource {
    pub(crate) fn is_live(&self, now: u64) -> bool {
        self.gone_at.is_none_or(|gone| gone > now)
    }

    /// Whether a tag search or inventory answering from a snapshot at `at` lists it
    pub(crate) fn is_listed(&self, at: u64) -> bool {
        self.visible_at <= at && self.is_live(at)
    }

    /// Whether a read by ID at `now` finds it
    pub(crate) fn is_readable(&self, now: u64) -> bool {
        self.readable_at <= now && self.is_live(now)
    }
}

/// A second resource a create delivered twice made
#[derive(Clone, Copy, Debug)]
pub(crate) struct Twin {
    /// When it was made
    pub(crate) made: u64,
    /// The last time its holding claimed it, as a slot whose create answer never arrived
    /// claims every resource of its kind until its lease ends
    pub(crate) claimed_at: u64,
}

#[derive(Default)]
pub(crate) struct Cloud {
    /// Second resources a create delivered twice made
    pub(crate) twins: BTreeMap<ResourceId, Twin>,
    pub(crate) resources: BTreeMap<ResourceId, Resource>,
    /// The first answer to each request that carried a client token, which a provider with
    /// idempotent creates gives again to a repeat, whether it launched or was refused
    pub(crate) client_tokens: BTreeMap<String, Vec<u8>>,
    next_number: u64,
}

impl Cloud {
    pub(crate) fn live(&self, now: u64) -> impl Iterator<Item = (&ResourceId, &Resource)> {
        self.resources
            .iter()
            .filter(move |(_, resource)| resource.is_live(now))
    }

    /// Returns a number no resource or request has used, for a fake API's IDs
    pub(crate) const fn next_number(&mut self) -> u64 {
        self.next_number += 1;
        self.next_number
    }

    /// Records a resource a fake API created, with the visibility a create at `now` gets
    pub(crate) fn add(&mut self, id: ResourceId, resource: Resource) {
        let previous = self.resources.insert(id.clone(), resource);
        assert!(previous.is_none(), "the fake API reused resource ID {id}");
    }
}

impl World {
    /// A new resource created now: when reads by ID and lists first see it
    ///
    /// `lagging_reads` is true for a provider whose reads by ID may miss a new resource,
    /// which only EC2 does, and only with [`Faults::id_read_lag`](crate::Faults::id_read_lag)
    /// on.
    pub(crate) fn new_resource(
        &mut self,
        tags: ManagedTags<MachineKind>,
        wire: Value,
        lagging_reads: bool,
    ) -> Resource {
        let now = self.now;
        let visible_at = now + self.rng.range(0, MAX_LIST_LAG);
        let readable_at = if lagging_reads && self.faults.id_read_lag {
            now + self.rng.range(0, MAX_READ_LAG)
        } else {
            now
        };

        Resource {
            tags,
            wire,
            readable_at,
            visible_at,
            gone_at: None,
        }
    }

    /// Starts deleting a live resource, which disappears after a seeded delay
    pub(crate) fn start_delete(&mut self, id: &ResourceId) {
        let removal = if self.rng.chance(100) {
            self.rng.range(secs(30), secs(300))
        } else {
            self.rng.range(0, secs(20))
        };
        let now = self.now;
        if let Some(resource) = self.cloud.resources.get_mut(id)
            && resource.gone_at.is_none_or(|gone| gone > now + removal)
        {
            resource.gone_at = Some(now + removal);
        }
    }

    /// Whether a place refuses a billed create for lack of stock, which acts on nothing
    pub(crate) fn refuses_stock(&mut self) -> bool {
        let refused = self.rng.chance(30);
        if refused {
            self.stats.out_of_stock += 1;
        }

        refused
    }

    /// A time while a request sent at `sent` was in flight, which a list may answer from
    pub(crate) fn snapshot_at(&mut self, sent: u64) -> u64 {
        self.rng.range(sent, self.now)
    }
}
