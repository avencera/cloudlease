//! A single-threaded executor that polls tasks in a fixed order
//!
//! Tasks never wake themselves: a task waits only on a [`Call`](crate::world::Call), which the
//! driver completes, and the driver polls every task after each completion. Polling in spawn
//! order keeps the interleaving a function of the seed.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use cloudlease_core::ids::OwnerId;

use crate::world::Effect;

/// A future the executor polls, and what it may do
pub(crate) struct Task {
    pub(crate) label: String,
    pub(crate) effect: Effect,
    /// The run object whose handler this is, which a reset of that object drops
    pub(crate) owner: Option<OwnerId>,
    pub(crate) future: Pin<Box<dyn Future<Output = ()>>>,
}

impl Task {
    pub(crate) fn new(
        label: String,
        effect: Effect,
        owner: Option<OwnerId>,
        future: impl Future<Output = ()> + 'static,
    ) -> Self {
        Self {
            label,
            effect,
            owner,
            future: Box::pin(future),
        }
    }
}

#[derive(Default)]
pub(crate) struct Executor {
    tasks: Vec<Task>,
}

impl Executor {
    pub(crate) fn spawn(&mut self, task: Task) {
        self.tasks.push(task);
    }

    /// Polls every task once and returns the labels of those that finished
    pub(crate) fn poll_all(&mut self) -> Vec<String> {
        let mut context = Context::from_waker(Waker::noop());
        let mut finished = Vec::new();
        self.tasks
            .retain_mut(|task| match task.future.as_mut().poll(&mut context) {
                Poll::Ready(()) => {
                    finished.push(task.label.clone());
                    false
                }
                Poll::Pending => true,
            });

        finished
    }

    /// Drops every handler of `owner`, as an object reset does
    pub(crate) fn cancel(&mut self, owner: &OwnerId) -> Vec<String> {
        let mut cancelled = Vec::new();
        self.tasks.retain(|task| {
            let keep = task.owner.as_ref() != Some(owner);
            if !keep {
                cancelled.push(task.label.clone());
            }
            keep
        });

        cancelled
    }

    pub(crate) fn running(&self) -> impl Iterator<Item = &str> {
        self.tasks.iter().map(|task| task.label.as_str())
    }

    /// Reports whether a handler of `owner` is running
    pub(crate) fn busy(&self, owner: &OwnerId) -> bool {
        self.tasks
            .iter()
            .any(|task| task.owner.as_ref() == Some(owner))
    }

    /// Returns the labels of running tasks that may still take a permit or create a resource
    pub(crate) fn acquiring(&self) -> impl Iterator<Item = &str> {
        self.tasks
            .iter()
            .filter(|task| task.effect == Effect::Acquires)
            .map(|task| task.label.as_str())
    }
}
