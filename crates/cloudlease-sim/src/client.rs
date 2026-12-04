//! Calls from the client app and its machines to run objects, across a faulty network
//!
//! A call may fail before it reaches the object, reach it and lose the answer, or wait past
//! the client's timeout while the object is slow or was reset. The object serves it as one
//! of its handlers, which a reset of the object drops; the client never learns which.

use std::{
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use cloudlease_core::ids::OwnerId;
use cloudlease_machines::{
    config::MachinesConfig,
    object::Reply,
    wire::{ApiError, RunCall},
};

use crate::{
    Sabotage,
    app::Object,
    exec::Task,
    gate::Delivery,
    world::{Call, Effect, Sim, call, secs},
};

/// How long a client waits for a run object's answer
const CLIENT_TIMEOUT: u64 = secs(60);

/// What a client call came back with, or `None` when no answer arrived
pub(crate) type Answered = Option<Result<Reply, ApiError>>;

/// The client side of every run object call
#[derive(Clone)]
pub(crate) struct Clients {
    pub(crate) sim: Sim,
    pub(crate) config: Rc<MachinesConfig>,
    pub(crate) sabotage: Option<Sabotage>,
}

impl Clients {
    /// Sends one call to `owner`'s run object; `effect` says whether its handler may take a
    /// permit or create a resource
    pub(crate) async fn send(
        &self,
        owner: &OwnerId,
        label: &str,
        run_call: RunCall,
        effect: Effect,
    ) -> Answered {
        let (there, back, delivery) = {
            let mut world = self.sim.borrow_mut();
            (
                world.object_latency(),
                world.object_latency(),
                world.delivery(),
            )
        };
        call(&self.sim, there, format!("send {label}"), |_| ()).await;
        if matches!(delivery, Delivery::Fail) {
            self.sim
                .borrow_mut()
                .log(format!("{label}: never reached {owner}"));
            return None;
        }

        let id = self.sim.borrow_mut().answer_id();
        let object = Object::new(&self.sim, owner, &self.config, self.sabotage);
        let sim = self.sim.clone();
        let handler = async move {
            let answer = object.handle(run_call).await;
            sim.borrow_mut().answers.insert(id, answer);
        };
        self.sim.borrow_mut().spawns.push(Task::new(
            format!("handle {label}"),
            effect,
            Some(owner.clone()),
            handler,
        ));
        let timer = call(
            &self.sim,
            CLIENT_TIMEOUT,
            format!("{label} timeout"),
            |_| (),
        );
        let answer = Answer {
            sim: self.sim.clone(),
            id,
            timer,
        }
        .await;
        let Some(answer) = answer else {
            self.sim
                .borrow_mut()
                .log(format!("{label}: no answer in time"));
            return None;
        };

        call(&self.sim, back, format!("answer {label}"), |_| ()).await;
        if matches!(delivery, Delivery::Lost) {
            let mut world = self.sim.borrow_mut();
            world.stats.lost_answers += 1;
            world.log(format!("{label}: answer lost"));
            return None;
        }

        Some(answer)
    }
}

/// A handler's answer, or `None` once the client's timer runs out
struct Answer {
    sim: Sim,
    id: u64,
    timer: Call<()>,
}

impl Future for Answer {
    type Output = Option<Result<Reply, ApiError>>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(answer) = self.sim.borrow_mut().answers.remove(&self.id) {
            return Poll::Ready(Some(answer));
        }
        match Pin::new(&mut self.timer).poll(context) {
            Poll::Ready(()) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}
