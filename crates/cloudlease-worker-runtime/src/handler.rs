//! Typed workload handler surface for the leased-work runtime
//!
//! A [`WorkloadHandler`] declares its [`WorkloadCapabilities`], runs a local
//! self-check, and executes one assignment at a time. The runtime owns the
//! completion identity: the handler returns only the application result and its
//! proof (see [`WorkHandlerResult`](crate::WorkHandlerResult)), and the runtime
//! stamps the queue, unit, lease, and mutation identity onto the submitted
//! envelope. A handler therefore cannot complete a lease it does not own.
//!
//! [`BlockingWorkloadHandler`] plus [`BlockingAdapter`] carry the same contract
//! for synchronous compute. The adapter runs the blocking handler on
//! [`tokio::task::spawn_blocking`] and shares one cancellation source with it, so
//! the runtime can stop the compute cooperatively before the lease safety
//! deadline. A blocking task cannot be aborted, so the handler must observe
//! [`BlockingWorkContext::is_cancelled`] and return promptly.

use std::{
    borrow::Borrow,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use cloudlease_queue::{
    ArtifactAccessSpec, ArtifactAccessUrl, WorkAssignment, WorkFailureReason, WorkProgress,
    WorkloadCapabilities,
};
use tokio::sync::{Notify, watch};

use crate::{
    artifact::{ArtifactAccessBroker, ArtifactAccessError},
    runtime::{WorkHandlerFailure, WorkHandlerResult},
};

/// An asynchronous typed handler for one workload family
///
/// The runtime calls [`Self::capabilities`] before the pre-claim handshake,
/// [`Self::self_check`] before its first claim, and [`Self::execute`] once per
/// claimed assignment. Returned futures must be `Send` so the runtime can drive
/// them alongside lease renewal.
pub trait WorkloadHandler: Send + Sync {
    /// Returns the capability document published by this workload image
    fn capabilities(&self) -> WorkloadCapabilities;

    /// Verifies local prerequisites before the worker claims paid work
    fn self_check(&self) -> impl Future<Output = Result<(), WorkFailureReason>> + Send;

    /// Executes one assignment, reporting progress and observing cancellation
    ///
    /// The returned [`WorkHandlerResult`] carries only the application result and
    /// its proof; the runtime binds the lease identity onto the completion
    fn execute(
        &self,
        assignment: WorkAssignment,
        context: WorkContext,
    ) -> impl Future<Output = Result<WorkHandlerResult, WorkHandlerFailure>> + Send;
}

/// A synchronous typed handler for one workload family
///
/// Use this trait for CPU-bound work that cannot yield to an async runtime. Wrap
/// it in a [`BlockingAdapter`] to obtain a [`WorkloadHandler`]. The handler must
/// poll [`BlockingWorkContext::is_cancelled`] on a bounded cadence and return
/// promptly once it observes cancellation, because the runtime cannot abort a
/// blocking task after the lease safety deadline.
pub trait BlockingWorkloadHandler: Send + Sync + 'static {
    /// Returns the capability document published by this workload image
    fn capabilities(&self) -> WorkloadCapabilities;

    /// Verifies local prerequisites before the worker claims paid work
    fn self_check(&self) -> Result<(), WorkFailureReason>;

    /// Executes one assignment on a blocking thread
    fn execute(
        &self,
        assignment: WorkAssignment,
        context: BlockingWorkContext,
    ) -> Result<WorkHandlerResult, WorkHandlerFailure>;
}

/// Adapts a [`BlockingWorkloadHandler`] into an async [`WorkloadHandler`]
///
/// The adapter runs the blocking handler on [`tokio::task::spawn_blocking`] and
/// forwards one shared cancellation source, so a runtime cancellation reaches the
/// blocking compute through [`BlockingWorkContext::is_cancelled`]. This is a
/// wrapper type rather than a blanket `impl WorkloadHandler for T: Blocking…`
/// because a blanket impl would, by coherence, forbid a native async handler.
pub struct BlockingAdapter<H> {
    handler: Arc<H>,
}

impl<H: BlockingWorkloadHandler> BlockingAdapter<H> {
    /// Wraps a blocking handler so the runtime can drive it asynchronously
    pub fn new(handler: H) -> Self {
        Self {
            handler: Arc::new(handler),
        }
    }
}

impl<H: BlockingWorkloadHandler> WorkloadHandler for BlockingAdapter<H> {
    fn capabilities(&self) -> WorkloadCapabilities {
        self.handler.capabilities()
    }

    async fn self_check(&self) -> Result<(), WorkFailureReason> {
        let handler = Arc::clone(&self.handler);
        match tokio::task::spawn_blocking(move || handler.self_check()).await {
            Ok(result) => result,
            Err(_) => Err(panicked_self_check_reason()),
        }
    }

    async fn execute(
        &self,
        assignment: WorkAssignment,
        context: WorkContext,
    ) -> Result<WorkHandlerResult, WorkHandlerFailure> {
        let handler = Arc::clone(&self.handler);
        let runtime_handle = context
            .runtime_handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        let blocking_context = BlockingWorkContext {
            cancellation: context.cancellation.clone(),
            progress: context.progress.clone(),
            artifact_access: context.artifact_access.clone(),
            runtime_handle,
        };
        // spawn_blocking cannot be aborted; the shared cancellation flag is the
        // only way the runtime stops this compute, so the handler must poll it
        let handle =
            tokio::task::spawn_blocking(move || handler.execute(assignment, blocking_context));
        match handle.await {
            Ok(result) => result,
            Err(_) => Err(WorkHandlerFailure::panicked()),
        }
    }
}

fn panicked_self_check_reason() -> WorkFailureReason {
    WorkFailureReason::new("blocking self-check panicked")
        .expect("static self-check reason satisfies protocol bounds")
}

/// A one-shot cooperative cancellation source shared across a lease
///
/// The runtime signals cancellation before the lease safety deadline and again
/// on durable queue cancellation or lease loss. Both the async and blocking
/// contexts read the same flag, so a runtime signal reaches blocking compute
/// without the async task being polled.
#[derive(Clone)]
pub(crate) struct Cancellation(Arc<CancellationInner>);

/// Why a lease cancellation was signalled
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancellationReason {
    Requested = 1,
    QueueCancelled = 2,
    LeaseLost = 3,
    Deadline = 4,
}

struct CancellationInner {
    cancelled: AtomicBool,
    reason: AtomicU8,
    notify: Notify,
}

impl Cancellation {
    pub(crate) fn new() -> Self {
        Self(Arc::new(CancellationInner {
            cancelled: AtomicBool::new(false),
            reason: AtomicU8::new(CancellationReason::Requested as u8),
            notify: Notify::new(),
        }))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancel_with(CancellationReason::Requested);
    }

    pub(crate) fn cancel_with(&self, reason: CancellationReason) {
        let _ = self.0.reason.compare_exchange(
            CancellationReason::Requested as u8,
            reason as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.0.cancelled.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    pub(crate) fn cancel_with_lease_loss(&self) {
        self.cancel_with(CancellationReason::LeaseLost);
    }

    pub(crate) fn cancel_with_queue_cancelled(&self) {
        self.cancel_with(CancellationReason::QueueCancelled);
    }

    pub(crate) fn reason(&self) -> Option<CancellationReason> {
        match self.0.reason.load(Ordering::Acquire) {
            value if value == CancellationReason::Requested as u8 => {
                Some(CancellationReason::Requested)
            }
            value if value == CancellationReason::QueueCancelled as u8 => {
                Some(CancellationReason::QueueCancelled)
            }
            value if value == CancellationReason::LeaseLost as u8 => {
                Some(CancellationReason::LeaseLost)
            }
            value if value == CancellationReason::Deadline as u8 => {
                Some(CancellationReason::Deadline)
            }
            _ => None,
        }
    }

    pub(crate) async fn cancelled(&self) {
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        if self.is_cancelled() {
            return;
        }
        // arm the waiter before the final flag check so a concurrent cancel that
        // fires after the check still wakes this task; cancellation is one-shot,
        // so one notification is enough
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// A bounded, coalescing, monotonic progress reporter for one lease
///
/// Progress is delivered through a single-slot channel, so only the latest
/// observation survives until the runtime drains it on the next renewal. A
/// backward observation is rejected and never sent.
#[derive(Clone)]
pub(crate) struct ProgressReporter {
    sender: watch::Sender<Option<WorkProgress>>,
}

impl ProgressReporter {
    fn report(&self, progress: WorkProgress) -> Result<(), ProgressRejected> {
        if let Some(previous) = *self.sender.borrow() {
            progress
                .validate_monotonic_after(previous)
                .map_err(|_| ProgressRejected)?;
        }
        // the receiver is the runtime; a closed channel means the lease is ending
        let _ = self.sender.send(Some(progress));
        Ok(())
    }
}

/// A progress observation moved a lease backwards and was rejected
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressRejected;

impl std::fmt::Display for ProgressRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("progress observation moved the lease backwards")
    }
}

impl std::error::Error for ProgressRejected {}

/// Per-assignment async handler context: cancellation and progress
pub struct WorkContext {
    cancellation: Cancellation,
    progress: ProgressReporter,
    artifact_access: Option<ArtifactAccessBroker>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl WorkContext {
    /// Returns whether the runtime has signalled cancellation
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Resolves once the runtime signals cancellation
    pub async fn cancelled(&self) {
        self.cancellation.cancelled().await;
    }

    /// Records a monotonic progress observation for the next lease renewal
    ///
    /// A backward observation is rejected with [`ProgressRejected`] and is not
    /// sent. Successive observations coalesce: only the latest reaches a renewal.
    pub fn report_progress(&self, progress: WorkProgress) -> Result<(), ProgressRejected> {
        self.progress.report(progress)
    }

    /// Returns the assignment-scoped artifact access broker, when enabled
    #[must_use]
    pub fn artifact_access(&self) -> Option<&ArtifactAccessBroker> {
        self.artifact_access.as_ref()
    }

    /// Resolves one exact artifact declaration from the current assignment
    pub async fn resolve_artifact_access<S>(
        &self,
        spec: S,
    ) -> Result<ArtifactAccessUrl, ArtifactAccessError>
    where
        S: Borrow<ArtifactAccessSpec>,
    {
        if self.cancellation.is_cancelled() {
            return Err(ArtifactAccessError::Cancelled);
        }
        let Some(broker) = &self.artifact_access else {
            return Err(ArtifactAccessError::Undeclared);
        };
        broker.resolve(spec).await
    }

    pub(crate) fn set_artifact_access(&mut self, artifact_access: ArtifactAccessBroker) {
        self.artifact_access = Some(artifact_access);
    }
}

/// Per-assignment blocking handler context: cancellation and progress
pub struct BlockingWorkContext {
    cancellation: Cancellation,
    progress: ProgressReporter,
    artifact_access: Option<ArtifactAccessBroker>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl BlockingWorkContext {
    /// Returns whether the runtime has signalled cancellation
    ///
    /// A blocking handler must poll this on a bounded cadence and return promptly
    /// once it returns `true`, because the runtime cannot abort blocking compute.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Records a monotonic progress observation for the next lease renewal
    pub fn report_progress(&self, progress: WorkProgress) -> Result<(), ProgressRejected> {
        self.progress.report(progress)
    }

    /// Returns the assignment-scoped artifact access broker, when enabled
    #[must_use]
    pub fn artifact_access(&self) -> Option<&ArtifactAccessBroker> {
        self.artifact_access.as_ref()
    }

    /// Resolves one exact artifact declaration from the current assignment
    pub fn resolve_artifact_access<S>(
        &self,
        spec: S,
    ) -> Result<ArtifactAccessUrl, ArtifactAccessError>
    where
        S: Borrow<ArtifactAccessSpec>,
    {
        if self.cancellation.is_cancelled() {
            return Err(ArtifactAccessError::Cancelled);
        }
        let Some(broker) = &self.artifact_access else {
            return Err(ArtifactAccessError::Undeclared);
        };
        let Some(runtime_handle) = &self.runtime_handle else {
            return Err(ArtifactAccessError::RuntimeUnavailable);
        };
        runtime_handle.block_on(broker.resolve(spec))
    }
}

/// The runtime-owned progress channel drained on each lease renewal
pub(crate) struct ProgressChannel {
    receiver: watch::Receiver<Option<WorkProgress>>,
}

impl ProgressChannel {
    /// Returns the latest coalesced progress observation, if any
    pub(crate) fn latest(&self) -> Option<WorkProgress> {
        *self.receiver.borrow()
    }

    pub(crate) fn clone_receiver(&self) -> watch::Receiver<Option<WorkProgress>> {
        self.receiver.clone()
    }
}

/// Builds one lease's cancellation source, handler context, and drain handle
pub(crate) fn lease_channels() -> (Cancellation, WorkContext, ProgressChannel) {
    let cancellation = Cancellation::new();
    let (sender, receiver) = watch::channel(None);
    let context = WorkContext {
        cancellation: cancellation.clone(),
        progress: ProgressReporter { sender },
        artifact_access: None,
        runtime_handle: tokio::runtime::Handle::try_current().ok(),
    };
    (cancellation, context, ProgressChannel { receiver })
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU16,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::SeqCst},
        },
        time::Duration,
    };

    use cloudlease_queue::{
        CancellationSupport, LeaseId, ProtocolVersions, ResumeSupport, SchemaVersion,
        SchemaVersions, WorkAssignment, WorkFailureCategory, WorkFailureReason, WorkPayloadDigest,
        WorkProgress, WorkQueueId, WorkUnitId, WorkloadCapabilities, WorkloadFamily,
    };

    use super::{
        BlockingAdapter, BlockingWorkContext, BlockingWorkloadHandler, WorkloadHandler,
        lease_channels,
    };
    use crate::runtime::{WorkHandlerFailure, WorkHandlerResult};

    fn sample_capabilities() -> WorkloadCapabilities {
        let schema = SchemaVersions::new(vec![SchemaVersion::new(1).unwrap()]).unwrap();
        WorkloadCapabilities {
            protocol_versions: ProtocolVersions::new(vec![2]).unwrap(),
            workload_family: WorkloadFamily::new("fixture").unwrap(),
            request_schemas: schema.clone(),
            result_schemas: schema.clone(),
            proof_schemas: schema,
            max_payload_bytes: 1_024.try_into().unwrap(),
            max_result_bytes: 1_024.try_into().unwrap(),
            progress: None,
            cancellation: CancellationSupport::Cooperative,
            resume: ResumeSupport::UnitBoundary,
        }
    }

    fn sample_assignment() -> WorkAssignment {
        let workload_payload = serde_json::json!({"campaign": "fixture"});
        let payload = serde_json::json!({});
        WorkAssignment {
            queue_id: "01912345-6789-7abc-8def-0123456789ab"
                .parse::<WorkQueueId>()
                .unwrap(),
            unit_id: WorkUnitId::new("unit-0").unwrap(),
            workload_payload_digest: WorkPayloadDigest::digest(
                serde_json::to_vec(&workload_payload).unwrap(),
            ),
            workload_payload,
            payload_digest: WorkPayloadDigest::digest(serde_json::to_vec(&payload).unwrap()),
            payload,
            progress_total: None,
            ordinal: 0,
            lease_id: LeaseId::new().unwrap(),
            attempt: NonZeroU16::new(1).unwrap(),
            issued_at_unix_seconds: 1,
            expires_at_unix_seconds: 2,
            artifact_access: cloudlease_queue::ArtifactAccessState::disabled(),
        }
    }

    fn progress(completed: u64) -> WorkProgress {
        WorkProgress::new(completed, None, None).unwrap()
    }

    #[test]
    fn backward_progress_is_rejected_and_forward_progress_coalesces() {
        let (_cancellation, context, channel) = lease_channels();
        assert!(channel.latest().is_none());

        context.report_progress(progress(5)).unwrap();
        context.report_progress(progress(9)).unwrap();
        // a backward observation is refused and does not overwrite the latest
        assert!(context.report_progress(progress(4)).is_err());
        assert_eq!(channel.latest().unwrap().completed_units(), 9);
    }

    struct SpinningHandler {
        entered: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    impl BlockingWorkloadHandler for SpinningHandler {
        fn capabilities(&self) -> WorkloadCapabilities {
            sample_capabilities()
        }

        fn self_check(&self) -> Result<(), WorkFailureReason> {
            Ok(())
        }

        fn execute(
            &self,
            _assignment: WorkAssignment,
            context: BlockingWorkContext,
        ) -> Result<WorkHandlerResult, WorkHandlerFailure> {
            self.entered.store(true, SeqCst);
            while !context.is_cancelled() {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.stopped.store(true, SeqCst);
            Err(WorkHandlerFailure::new(
                WorkFailureCategory::DeadlineExceeded,
                WorkFailureReason::new("stopped on cancellation").unwrap(),
            ))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_adapter_stops_compute_when_cancelled() {
        let entered = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let adapter = BlockingAdapter::new(SpinningHandler {
            entered: Arc::clone(&entered),
            stopped: Arc::clone(&stopped),
        });
        let (cancellation, context, _channel) = lease_channels();
        let execution = adapter.execute(sample_assignment(), context);
        tokio::pin!(execution);

        // drive the future until the blocking thread has actually started spinning
        tokio::time::timeout(Duration::from_secs(5), async {
            while !entered.load(SeqCst) {
                tokio::select! {
                    _ = &mut execution => panic!("handler returned before cancellation"),
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("blocking handler starts");
        assert!(!stopped.load(SeqCst));

        cancellation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), execution)
            .await
            .expect("adapter returns promptly after cancellation");
        assert!(stopped.load(SeqCst), "blocking compute must stop");
        assert!(result.is_err());
    }
}
