//! The run object's Durable Object: its SQLite storage, alarm, gate and environment behind
//! the seams of [`cloudlease_machines::object`], which holds the handlers

use cloudlease_core::{
    capacity::{AcquireRequest, ReleaseRequest},
    holding::Holding,
    ids::Generation,
    time::UnixMillis,
};
use cloudlease_machines::{
    alert::Alert,
    config::{MachineClass, MachinesConfig},
    ids::{ClassName, RequestId},
    inspect::SummaryRequest,
    object::{self, Host, Level, ObjectError, RunObject},
    provider::MachineKind,
    run::{MachineRecord, RunRecord},
    spend::{IndexedRun, SpendWindow},
    wire::{ApiError, ErrorCode, RunCall},
};
use cloudlease_worker::{
    alarm::ObjectAlarm,
    capacity::{self, CapacityClient},
    error::{CloudleaseError, CloudleaseResult},
    http::read_json,
    owner::{self, SWEEP_PATH},
    runtime::{self, WorkersRuntime},
    store::HoldingStore,
};
use worker::{DurableObject, Env, Method, Request, Response, State, durable_object};

use crate::{
    GATE, GATE_OBJECT,
    app::{
        alerts::notify,
        api::CALL_PATH,
        index::record_run,
        inspect::RUN_SUMMARY_PATH,
        settings::{
            MachineProviders, answer, config, error_response, internal, provider, require_provider,
        },
        spend::RUN_SPEND_PATH,
        store::RunStore,
    },
};

/// One run's records, holdings and alarm
#[durable_object(alarm)]
pub struct Run {
    state: State,
    env: Env,
}

impl DurableObject for Run {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, mut request: Request) -> worker::Result<Response> {
        let path = request.path();
        if request.method() == Method::Post && path == SWEEP_PATH {
            let holdings = HoldingStore::open(self.state.storage().sql())?;
            return owner::answer_sweep::<MachineKind>(&holdings, &mut request, runtime::now())
                .await;
        }
        if request.method() == Method::Post && path == RUN_SPEND_PATH {
            let window: SpendWindow = match read_json(&mut request).await {
                Ok(window) => window,
                Err(error) => return error.into_response(),
            };
            let stores = Stores::open(&self.state)?;
            let storage = self.state.storage();
            let host = WorkerHost { env: &self.env };
            let alarm = ObjectAlarm(&storage);
            let spend = RunObject::new(&host, &stores, &alarm)
                .spend(window)
                .map_err(raise)?;
            return match spend {
                Some(spend) => answer(200, &spend).or_else(|error| error_response(&error)),
                None => error_response(&ApiError::new(ErrorCode::RunNotFound, "no such run")),
            };
        }
        if request.method() == Method::Post && path == RUN_SUMMARY_PATH {
            let summary_request: SummaryRequest = match read_json(&mut request).await {
                Ok(summary_request) => summary_request,
                Err(error) => return error.into_response(),
            };
            let stores = Stores::open(&self.state)?;
            let storage = self.state.storage();
            let host = WorkerHost { env: &self.env };
            let alarm = ObjectAlarm(&storage);
            let summary = RunObject::new(&host, &stores, &alarm)
                .summary(summary_request)
                .map_err(raise)?;
            return match summary {
                Some(summary) => answer(200, &summary).or_else(|error| error_response(&error)),
                None => error_response(&ApiError::new(ErrorCode::RunNotFound, "no such run")),
            };
        }
        if request.method() != Method::Post || path != CALL_PATH {
            return error_response(&ApiError::new(ErrorCode::NotFound, "no such route"));
        }

        let call: RunCall = match read_json(&mut request).await {
            Ok(call) => call,
            Err(error) => return error.into_response(),
        };
        let replied = match Stores::open(&self.state) {
            Ok(stores) => {
                let storage = self.state.storage();
                let host = WorkerHost { env: &self.env };
                RunObject::new(&host, &stores, &ObjectAlarm(&storage))
                    .handle(call)
                    .await
            }
            Err(error) => Err(internal(error)),
        };
        match replied.and_then(|reply| answer(reply.status, &reply.body)) {
            Ok(response) => Ok(response),
            Err(error) => error_response(&error),
        }
    }

    async fn alarm(&self) -> worker::Result<Response> {
        let stores = Stores::open(&self.state)?;
        let storage = self.state.storage();
        let host = WorkerHost { env: &self.env };
        RunObject::new(&host, &stores, &ObjectAlarm(&storage))
            .alarm()
            .await
            .map_err(raise)?;

        Response::empty()
    }
}

/// Raises a run object failure from the Worker, a storage exception as it came
fn raise(error: ObjectError) -> worker::Error {
    match error {
        ObjectError::Store(error) => match error.downcast::<CloudleaseError>() {
            Ok(error) => (*error).into(),
            Err(error) => worker::Error::RustError(error.to_string()),
        },
        other => worker::Error::RustError(other.to_string()),
    }
}

/// The run object's tables in its SQLite storage
struct Stores {
    runs: RunStore,
    holdings: HoldingStore,
}

impl Stores {
    fn open(state: &State) -> CloudleaseResult<Self> {
        let storage = state.storage();

        Ok(Self {
            runs: RunStore::open(storage.sql())?,
            holdings: HoldingStore::open(storage.sql())?,
        })
    }
}

impl object::Storage for Stores {
    type Error = CloudleaseError;

    fn run(&self) -> CloudleaseResult<Option<RunRecord>> {
        self.runs.run()
    }

    fn put_run(&self, run: &RunRecord) -> CloudleaseResult<()> {
        self.runs.put_run(run)
    }

    fn records(&self) -> CloudleaseResult<Vec<MachineRecord>> {
        self.runs.records()
    }

    fn record(&self, generation: Generation) -> CloudleaseResult<Option<MachineRecord>> {
        self.runs.record(generation)
    }

    fn by_request(&self, request_id: RequestId) -> CloudleaseResult<Option<MachineRecord>> {
        self.runs.by_request(request_id)
    }

    fn put_record(&self, record: &MachineRecord) -> CloudleaseResult<()> {
        self.runs.put_record(record)
    }

    fn delete_record(&self, generation: Generation) -> CloudleaseResult<()> {
        self.runs.delete_record(generation)
    }

    fn next_generation(&self) -> CloudleaseResult<Generation> {
        self.runs.next_generation()
    }

    fn holding(&self, generation: Generation) -> CloudleaseResult<Option<Holding<MachineKind>>> {
        self.holdings.get(generation)
    }

    fn holdings(&self) -> CloudleaseResult<Vec<Holding<MachineKind>>> {
        self.holdings.list()
    }

    fn put_holding(&self, holding: &Holding<MachineKind>, now: UnixMillis) -> CloudleaseResult<()> {
        self.holdings.put(holding, now)
    }
}

/// The gate object as the run object calls it
struct WorkerGate(CapacityClient);

impl object::Gate for WorkerGate {
    type Error = CloudleaseError;

    async fn acquire(&self, request: &AcquireRequest) -> CloudleaseResult<object::Acquired> {
        Ok(match self.0.acquire(request).await? {
            capacity::Acquired::Granted(permit) => object::Acquired::Granted(permit),
            capacity::Acquired::Exhausted => object::Acquired::Exhausted,
        })
    }

    async fn release(&self, request: &ReleaseRequest) -> CloudleaseResult<()> {
        self.0.release(request).await
    }
}

/// The Worker's environment as the run object reaches it
struct WorkerHost<'a> {
    env: &'a Env,
}

impl Host for WorkerHost<'_> {
    type Runtime = WorkersRuntime;
    type Provider = MachineProviders;
    type Gate = WorkerGate;

    fn runtime(&self) -> &WorkersRuntime {
        &WorkersRuntime
    }

    fn config(&self) -> Result<MachinesConfig, ApiError> {
        config(self.env)
    }

    fn require_provider(&self, name: &ClassName, class: &MachineClass) -> Result<(), ApiError> {
        require_provider(self.env, name, class)
    }

    fn provider(&self) -> MachineProviders {
        provider(self.env)
    }

    fn gate(&self) -> Result<WorkerGate, String> {
        CapacityClient::connect(self.env, GATE, GATE_OBJECT)
            .map(WorkerGate)
            .map_err(|error| error.to_string())
    }

    async fn index_run(&self, run: &IndexedRun) -> Result<(), String> {
        record_run(self.env, run)
            .await
            .map_err(|error| error.to_string())
    }

    async fn notify(&self, alert: &Alert) {
        notify(self.env, alert).await;
    }

    fn random_bytes(&self) -> Result<[u8; 32], String> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;

        Ok(bytes)
    }

    fn log(&self, level: Level, message: &str) {
        match level {
            Level::Warn => worker::console_warn!("{message}"),
            Level::Error => worker::console_error!("{message}"),
        }
    }
}
