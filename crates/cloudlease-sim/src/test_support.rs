//! Runs one future against a fresh world, completing its calls in time order, so a fake
//! API can be checked through its real adapter

use std::{
    cell::RefCell,
    future::Future,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use cloudlease_core::capacity::CapacityLimit;

use crate::{
    Faults,
    gate::Gate,
    world::{Sim, World},
};

/// A world with seed `seed` and a healthy cloud, with no HTTP faults unless the world's
/// weather is changed
pub(crate) fn world(seed: u64, faults: Faults) -> Sim {
    let gate = Gate::new(CapacityLimit::new(10, 10).expect("a limit"));

    Rc::new(RefCell::new(World::new(seed, gate, faults, false)))
}

/// Polls `future` to completion, completing the world's calls in time order between polls
pub(crate) fn block_on<F: Future>(sim: &Sim, future: F) -> F::Output {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        let mut world = sim.borrow_mut();
        let due = world
            .next_op_at()
            .expect("a pending future waits on a call in flight");
        world.now = due;
        world.complete_next();
    }
}

/// Completes every call still in flight, such as a create the provider acts on after the
/// adapter gave up waiting for it
pub(crate) fn settle(sim: &Sim) {
    let mut world = sim.borrow_mut();
    while let Some(due) = world.next_op_at() {
        world.now = due;
        world.complete_next();
    }
}
