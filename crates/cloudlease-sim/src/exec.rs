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

struct Task {
    label: String,
    future: Pin<Box<dyn Future<Output = ()>>>,
}

#[derive(Default)]
pub(crate) struct Executor {
    tasks: Vec<Task>,
}

impl Executor {
    pub(crate) fn spawn(&mut self, label: String, future: impl Future<Output = ()> + 'static) {
        self.tasks.push(Task {
            label,
            future: Box::pin(future),
        });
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

    /// Drops every task whose label `matches`, as an object reset drops its handlers
    pub(crate) fn cancel(&mut self, matches: impl Fn(&str) -> bool) -> Vec<String> {
        let mut cancelled = Vec::new();
        self.tasks.retain(|task| {
            let keep = !matches(&task.label);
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
}
