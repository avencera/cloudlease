//! Permit release when provider collections share an ID

use std::{
    cell::{Cell, RefCell},
    convert::Infallible,
    future::{Future, poll_fn},
    task::{Context, Poll, Waker},
    time::Duration,
};

use cloudlease_core::{
    capacity::{Permit, PermitStatus, PermitUnits, ReleaseRequest},
    holding::Holding,
    ids::{Generation, LeaseId, OwnerId, PermitId, ResourceId},
    lease::{Lease, LeasePolicy},
    sweep::{Inventory, Observed, OwnerAnswer, OwnerQuery, answer},
    tags::{CeilingTag, ManagedTags, OwnerTags},
    time::UnixMillis,
};
use cloudlease_provider::{
    error::{ProviderError, ProviderErrorCode, ProviderResult},
    http::{LocalFuture, Runtime},
    latitude::{LatKind, LatSpec},
    provider::{CloudProvider, Presence},
    sweep::{ConfirmPolicy, DeleteOutcome, PermitGate, SweepOwners, run_sweep},
    trust::Trusted,
};

struct Provider {
    resources: Vec<Observed<LatKind>>,
    refuse_record: bool,
}

impl CloudProvider for Provider {
    type Kind = LatKind;
    type Trust = Trusted;
    type Spec = LatSpec;

    async fn create(&self, _: &OwnerTags, _: &LatSpec) -> ProviderResult<ResourceId> {
        unreachable!()
    }

    async fn find(
        &self,
        _: &OwnerId,
        _: Generation,
        _: LatKind,
    ) -> ProviderResult<Vec<ResourceId>> {
        unreachable!()
    }

    async fn inventory(&self) -> ProviderResult<Inventory<LatKind>> {
        Ok(Inventory {
            managed: self.resources.clone(),
            unrecognized: vec![],
            unlisted: vec![],
        })
    }

    async fn delete(&self, kind: LatKind, id: &ResourceId) -> ProviderResult<()> {
        assert_eq!(id.as_str(), "42");
        if self.refuse_record && kind == LatKind::UserData {
            return Err(ProviderError::new(
                ProviderErrorCode::PermissionDenied,
                false,
                "refused",
            ));
        }
        Ok(())
    }

    async fn presence(&self, kind: LatKind, _: &ResourceId) -> ProviderResult<Presence> {
        assert!(!self.refuse_record || kind == LatKind::Server);
        Ok(Presence::Absent)
    }
}

struct IdleOwners;

impl SweepOwners<LatKind> for IdleOwners {
    type Error = Infallible;

    async fn ask(
        &self,
        _: &OwnerId,
        _: &OwnerQuery<LatKind>,
    ) -> Result<OwnerAnswer<LatKind>, Infallible> {
        Ok(OwnerAnswer::default())
    }
}

struct Gate {
    permits: Vec<Permit>,
    releases: RefCell<Vec<PermitId>>,
}

impl PermitGate for Gate {
    type Error = Infallible;

    async fn permits(&self) -> Result<Vec<Permit>, Infallible> {
        Ok(self.permits.clone())
    }

    async fn release(&self, request: &ReleaseRequest) -> Result<(), Infallible> {
        self.releases.borrow_mut().push(request.permit_id.clone());
        Ok(())
    }
}

struct Clock;

impl Runtime for Clock {
    fn now_millis(&self) -> u64 {
        1000
    }
    fn sleep(&self, _: Duration) -> LocalFuture<'_, ()> {
        unreachable!()
    }
    fn random_u64(&self) -> u64 {
        unreachable!()
    }
}

fn suspect(owner: &str, generation: u64) -> Permit {
    Permit {
        permit_id: PermitId::parse(format!("permit-{owner}")).unwrap(),
        owner_id: OwnerId::parse(owner).unwrap(),
        generation: Generation::new(generation).unwrap(),
        units: PermitUnits::ONE,
        expires_at: UnixMillis::new(0).unwrap(),
        status: PermitStatus::Suspect,
    }
}

fn observed(kind: LatKind, permit: &Permit) -> Observed<LatKind> {
    Observed {
        id: ResourceId::parse("42").unwrap(),
        tags: ManagedTags {
            owner: permit.owner_id.clone(),
            generation: permit.generation,
            kind,
            ceiling: CeilingTag::Absent,
        },
    }
}

fn check_releases(permits: Vec<Permit>, refuse_record: bool, expected: &[&str]) {
    let provider = Provider {
        resources: vec![
            observed(LatKind::Server, &permits[0]),
            observed(LatKind::UserData, permits.last().unwrap()),
        ],
        refuse_record,
    };
    let gate = Gate {
        permits,
        releases: RefCell::default(),
    };
    let sweep = run_sweep(
        &provider,
        &Clock,
        &IdleOwners,
        Some(&gate),
        ConfirmPolicy::default(),
        UnixMillis::new(Clock.now_millis()).unwrap(),
    );
    let Poll::Ready(result) = std::pin::pin!(sweep).poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("all fake calls must complete immediately");
    };
    let report = result.unwrap();
    assert_eq!(report.owners_asked, gate.permits.len());
    assert_eq!(report.deletes.len(), 2);
    for delete in report.deletes {
        let resource = delete.report.resource;
        if refuse_record && resource.tags.kind == LatKind::UserData {
            assert!(matches!(
                delete.report.outcome,
                DeleteOutcome::Failed { .. }
            ));
        } else {
            assert_eq!(delete.report.outcome, DeleteOutcome::Gone);
        }
    }
    let releases = gate.releases.into_inner();
    assert_eq!(
        releases.iter().map(PermitId::as_str).collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn only_the_owner_of_the_deleted_server_recovers_its_permit() {
    check_releases(vec![suspect("a", 1), suspect("b", 2)], true, &["permit-a"]);
}

#[test]
fn a_surviving_record_keeps_the_shared_permit() {
    check_releases(vec![suspect("a", 1)], true, &[]);
}

#[test]
fn both_owners_recover_their_permits_when_both_resources_are_gone() {
    check_releases(
        vec![suspect("a", 1), suspect("b", 2)],
        false,
        &["permit-a", "permit-b"],
    );
}

#[test]
fn one_owner_recovers_its_permit_when_both_resources_are_gone() {
    check_releases(vec![suspect("a", 1)], false, &["permit-a"]);
}

struct OverlappingQueries {
    live: Holding<LatKind>,
    pause_first: Cell<bool>,
}

impl SweepOwners<LatKind> for OverlappingQueries {
    type Error = Infallible;

    async fn ask(
        &self,
        _: &OwnerId,
        query: &OwnerQuery<LatKind>,
    ) -> Result<OwnerAnswer<LatKind>, Infallible> {
        poll_fn(|cx| {
            if self.pause_first.replace(false) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(answer([&self.live], query, query.listed_at)))
        })
        .await
    }
}

#[test]
fn overlapping_sweeps_only_return_the_old_generations_permit() {
    let old = suspect("a", 1);
    let current = Permit {
        permit_id: PermitId::parse("new").unwrap(),
        ..suspect("a", 2)
    };
    let now = UnixMillis::new(1000).unwrap();
    let policy = LeasePolicy::new(Duration::from_secs(10), Duration::from_secs(60)).unwrap();
    let lease = Lease::start(LeaseId::parse("lease").unwrap(), &policy, now, None).unwrap();
    let record = observed(LatKind::UserData, &current);
    let live = Holding::leased(current.owner_id.clone(), current.generation, lease)
        .request(LatKind::UserData, now)
        .unwrap()
        .record_created(LatKind::UserData, record.id.clone(), now)
        .unwrap();
    let owners = OverlappingQueries {
        live,
        pause_first: Cell::new(true),
    };
    let first = Provider {
        resources: vec![observed(LatKind::Server, &old), record.clone()],
        refuse_record: true,
    };
    let second = Provider {
        resources: vec![record],
        refuse_record: true,
    };
    let gate = Gate {
        permits: vec![old.clone(), current],
        releases: RefCell::default(),
    };
    let mut cx = Context::from_waker(Waker::noop());
    let mut earlier = std::pin::pin!(run_sweep(
        &first,
        &Clock,
        &owners,
        Some(&gate),
        ConfirmPolicy::default(),
        now
    ));
    assert!(earlier.as_mut().poll(&mut cx).is_pending());

    // the server disappeared while the first sweep was waiting for its owner
    let mut later = std::pin::pin!(run_sweep(
        &second,
        &Clock,
        &owners,
        Some(&gate),
        ConfirmPolicy::default(),
        now
    ));
    let Poll::Ready(Ok(newer)) = later.as_mut().poll(&mut cx) else {
        panic!("second sweep must finish first")
    };
    assert!(newer.deletes.is_empty());
    assert_eq!(newer.released_permits, std::slice::from_ref(&old.permit_id));
    let Poll::Ready(Ok(older)) = earlier.as_mut().poll(&mut cx) else {
        panic!("first sweep must resume")
    };
    assert_eq!(older.deletes.len(), 1);
    assert_eq!(older.deletes[0].report.resource, first.resources[0]);
    assert_eq!(
        *gate.releases.borrow(),
        [old.permit_id.clone(), old.permit_id]
    );
}
