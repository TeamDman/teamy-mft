use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::machine::MachineConfig;
use crate::machine::daemon_log::daemon_log_hub;
use crate::machine::daemon_log::spawn_correlation_log_forwarder;
use crate::machine::daemon_log::stop_log_forwarder;
use crate::machine::ipc::ApplySignedUpdateRequest;
use crate::machine::ipc::ApplySignedUpdateResponse;
use crate::machine::ipc::CorrelationId;
use crate::machine::ipc::DegradedDriveStatus;
use crate::machine::ipc::LogStreamRequest;
use crate::machine::ipc::MachineDaemonRpc;
use crate::machine::ipc::MachineError;
use crate::machine::ipc::MachineErrorKind;
use crate::machine::ipc::PingResponse;
use crate::machine::ipc::RpcQueryResponse;
use crate::machine::ipc::StatusRequest;
use crate::machine::ipc::StatusResponse;
use crate::machine::live_drive_state::LiveDriveState;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupRequest;
use crate::query::QueryLimit;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QueryRowFilter;
use crate::query::QueryScope;
use crate::query::resolve_query_scopes;
use crate::query::visit_drive_batch_lookup_hits;
use crate::query::visit_drive_search_index_rows;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncPlan;
use crate::sync::SyncProgressEvent;
use crate::sync::SyncProgressReporter;
use crate::sync::SyncRequest;
use crate::windows_utils::string::EasyPCWSTR;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use rustc_hash::FxHashMap;
use std::ffi::c_void;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicIsize;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellationScope;
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::Instrument;
use tracing::debug;
use tracing::info;
use tracing::warn;
use windows::Win32::Foundation::NO_ERROR;
use windows::Win32::System::Services::RegisterServiceCtrlHandlerExW;
use windows::Win32::System::Services::SERVICE_ACCEPT_SHUTDOWN;
use windows::Win32::System::Services::SERVICE_ACCEPT_STOP;
use windows::Win32::System::Services::SERVICE_CONTROL_SHUTDOWN;
use windows::Win32::System::Services::SERVICE_CONTROL_STOP;
use windows::Win32::System::Services::SERVICE_RUNNING;
use windows::Win32::System::Services::SERVICE_START_PENDING;
use windows::Win32::System::Services::SERVICE_STATUS;
use windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE;
use windows::Win32::System::Services::SERVICE_STATUS_HANDLE;
use windows::Win32::System::Services::SERVICE_STOP_PENDING;
use windows::Win32::System::Services::SERVICE_STOPPED;
use windows::Win32::System::Services::SERVICE_TABLE_ENTRYW;
use windows::Win32::System::Services::SERVICE_WIN32_OWN_PROCESS;
use windows::Win32::System::Services::SetServiceStatus;
use windows::Win32::System::Services::StartServiceCtrlDispatcherW;

static SERVICE_STATUS_HANDLE_SLOT: AtomicIsize = AtomicIsize::new(0);
static SERVICE_CANCELLATION_TOKEN: StdMutex<Option<CancellationScope>> = StdMutex::new(None);

type DaemonPipeReader = Box<dyn tokio::io::AsyncRead + Send + Unpin>;
type DaemonPipeWriter = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;
type DaemonPipeLink = vox_stream::StreamLink<DaemonPipeReader, DaemonPipeWriter>;

struct MachineDaemonPipeAcceptor {
    addr: String,
    owner_sid: String,
    pending: Mutex<NamedPipeServer>,
}

#[derive(Debug)]
struct DaemonRuntimeState {
    owner_sid: String,
    sync_dir: std::path::PathBuf,
    console_pid: Option<u32>,
    drives: FxHashMap<DriveLetter, LiveDriveState>,
    degraded: FxHashMap<DriveLetter, String>,
    loading: FxHashMap<DriveLetter, String>,
    active_jobs: usize,
    warm_drive_letters: Vec<DriveLetter>,
    next_warm_drive_index: usize,
    warm_not_before: Instant,
}

#[derive(Debug, Clone)]
struct MachineDaemonService {
    config: MachineConfig,
    worker: DaemonWorker,
    cancellation_scope: CancellationScope,
    update_lock: Arc<Mutex<()>>,
}

#[derive(Debug)]
struct DaemonDriveQueryRows {
    rows: Vec<crate::query::QueryResultRow>,
    degraded: Option<(DriveLetter, String)>,
}

#[derive(Debug)]
struct DaemonQueryOutcome {
    rows: Vec<crate::query::QueryResultRow>,
}

#[derive(Debug)]
struct DaemonDriveBatchHits {
    hits: Vec<BatchLookupHit>,
    degraded: Option<(DriveLetter, String)>,
}

#[derive(Debug)]
struct DaemonBatchOutcome {
    hits: Vec<BatchLookupHit>,
}

enum DriveWorkerCommand {
    Query {
        query_plan: QueryPlan,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
        response: oneshot::Sender<Result<DaemonDriveQueryRows, MachineError>>,
    },
    QueryBatch {
        request: BatchLookupRequest,
        scopes: Vec<QueryScope>,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
        response: oneshot::Sender<Result<DaemonDriveBatchHits, MachineError>>,
    },
    Warm,
    Flush,
    Stop,
}

#[derive(Debug, Clone, Default)]
struct DriveWorkerStatusSnapshot {
    loaded: bool,
    loading: bool,
    snapshot_only: Option<String>,
    degraded: Option<String>,
    active_jobs: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveWorkerRuntimeMode {
    LiveObserved,
    PublishedIndexOnly,
}

#[derive(Clone)]
struct DriveWorker {
    drive: DriveLetter,
    tx: Sender<DriveWorkerCommand>,
    status: Arc<StdMutex<DriveWorkerStatusSnapshot>>,
    cancellation_token: CancellationToken,
}

enum DaemonWorkerCommand {
    Sync {
        sync_plan: SyncPlan,
        correlation_id: CorrelationId,
        progress: SyncProgressReporter,
        cancel: CancellationScope,
        response: oneshot::Sender<Result<(), MachineError>>,
    },
    Flush,
    Stop,
}

#[derive(Clone)]
struct DaemonWorker {
    tx: Sender<DaemonWorkerCommand>,
    status: Arc<StdMutex<DaemonWorkerStatusSnapshot>>,
    drive_workers: Arc<StdMutex<FxHashMap<DriveLetter, DriveWorker>>>,
    sync_dir: std::path::PathBuf,
    cancellation_token: CancellationToken,
    cancellation_scope: CancellationScope,
}

#[derive(Debug, Clone, Default)]
struct DaemonWorkerStatusSnapshot {
    loaded_drive_letters: Vec<DriveLetter>,
    loading_drive_letters: Vec<DriveLetter>,
    snapshot_only_drive_letters: Vec<DriveLetter>,
    degraded_drives: Vec<DegradedDriveStatus>,
    active_job_count: usize,
}

impl std::fmt::Debug for DaemonWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonWorker").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for DriveWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriveWorker")
            .field("drive", &self.drive)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct DriveWorkerState {
    drive: DriveLetter,
    sync_dir: std::path::PathBuf,
    mode: DriveWorkerRuntimeMode,
    state: Option<LiveDriveState>,
    snapshot_only: Option<String>,
    degraded: Option<String>,
    loading: bool,
    active_jobs: usize,
}

impl DriveWorker {
    fn start(
        drive: DriveLetter,
        sync_dir: std::path::PathBuf,
        mode: DriveWorkerRuntimeMode,
        cancellation_scope: &CancellationScope,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let status = Arc::new(StdMutex::new(DriveWorkerStatusSnapshot::default()));
        let status_for_thread = Arc::clone(&status);
        let (worker_cancellation_token, worker) =
            cancellation_scope.with_async_child_scope(move |scope| async move {
                let mut state = DriveWorkerState {
                    drive,
                    sync_dir,
                    mode,
                    state: None,
                    snapshot_only: None,
                    degraded: None,
                    loading: false,
                    active_jobs: 0,
                };
                run_drive_worker(&mut state, &rx, &status_for_thread, &scope);
                eyre::Ok(())
            });
        std::thread::Builder::new()
            .name(format!("teamy-mft-drive-{drive}"))
            .spawn(move || {
                let _ = futures::executor::block_on(worker);
            })
            .expect("failed to spawn daemon drive worker thread");
        Self {
            drive,
            tx,
            status,
            cancellation_token: worker_cancellation_token,
        }
    }

    async fn query(
        &self,
        query_plan: QueryPlan,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
    ) -> Result<DaemonDriveQueryRows, MachineError> {
        let (response, rx) = oneshot::channel();
        self.tx
            .send(DriveWorkerCommand::Query {
                query_plan,
                correlation_id,
                rpc_method,
                cancel,
                response,
            })
            .map_err(|_send_error| MachineError::degraded("daemon drive worker stopped"))?;
        rx.await
            .map_err(|_recv_error| MachineError::degraded("daemon drive worker stopped"))?
    }

    async fn query_batch(
        &self,
        request: BatchLookupRequest,
        scopes: Vec<QueryScope>,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
    ) -> Result<DaemonDriveBatchHits, MachineError> {
        let (response, rx) = oneshot::channel();
        self.tx
            .send(DriveWorkerCommand::QueryBatch {
                request,
                scopes,
                correlation_id,
                rpc_method,
                cancel,
                response,
            })
            .map_err(|_send_error| MachineError::degraded("daemon drive worker stopped"))?;
        rx.await
            .map_err(|_recv_error| MachineError::degraded("daemon drive worker stopped"))?
    }

    fn snapshot(&self) -> DriveWorkerStatusSnapshot {
        self.status
            .lock()
            .map_or_default(|snapshot| snapshot.clone())
    }

    fn flush(&self) {
        let _ = self.tx.send(DriveWorkerCommand::Flush);
    }

    fn warm(&self) {
        let _ = self.tx.send(DriveWorkerCommand::Warm);
    }

    fn stop(&self) {
        self.cancellation_token
            .request_cancel(format!("Drive {} worker stop requested", self.drive));
        let _ = self.tx.send(DriveWorkerCommand::Stop);
    }
}

impl DriveWorkerState {
    fn is_live_observed(&self) -> bool {
        self.mode == DriveWorkerRuntimeMode::LiveObserved
    }

    fn query_with_cancel(
        &mut self,
        request: &QueryPlan,
        cancel: &CancellationScope,
    ) -> Result<DaemonDriveQueryRows, MachineError> {
        if cancel.is_cancelled() {
            return Ok(DaemonDriveQueryRows {
                rows: Vec::new(),
                degraded: None,
            });
        }
        if self.mode == DriveWorkerRuntimeMode::PublishedIndexOnly || self.snapshot_only.is_some() {
            return query_published_drive(self.drive, &self.sync_dir, request)
                .map(|rows| DaemonDriveQueryRows {
                    rows,
                    degraded: self
                        .snapshot_only
                        .as_ref()
                        .map(|message| (self.drive, message.clone())),
                })
                .map_err(|error| MachineError::degraded(error.to_string()));
        }
        if let Err(error) = self.refresh(cancel) {
            if cancel.is_cancelled() {
                return Ok(DaemonDriveQueryRows {
                    rows: Vec::new(),
                    degraded: None,
                });
            }
            return match query_published_drive(self.drive, &self.sync_dir, request) {
                Ok(rows) => {
                    let message = format!(
                        "{}; served published cache for this drive instead",
                        error.message
                    );
                    self.mark_snapshot_only(message.clone());
                    Ok(DaemonDriveQueryRows {
                        rows,
                        degraded: Some((self.drive, message)),
                    })
                }
                Err(fallback_error) => Err(MachineError::degraded(format!(
                    "{}; published cache fallback also failed: {fallback_error}",
                    error.message
                ))),
            };
        }

        self.state
            .as_mut()
            .ok_or_else(|| MachineError::degraded(format!("Drive {} is not loaded", self.drive)))?
            .query(request, cancel)
            .map(|rows| DaemonDriveQueryRows {
                rows,
                degraded: None,
            })
    }

    fn query_batch_with_cancel(
        &mut self,
        request: &BatchLookupRequest,
        scopes: &[QueryScope],
        cancel: &CancellationScope,
    ) -> Result<DaemonDriveBatchHits, MachineError> {
        if cancel.is_cancelled() || request.needles.is_empty() {
            return Ok(DaemonDriveBatchHits {
                hits: Vec::new(),
                degraded: None,
            });
        }
        if self.mode == DriveWorkerRuntimeMode::PublishedIndexOnly || self.snapshot_only.is_some() {
            return query_published_drive_batch(
                self.drive,
                &self.sync_dir,
                request,
                scopes,
                cancel,
            )
            .map(|hits| DaemonDriveBatchHits {
                hits,
                degraded: self
                    .snapshot_only
                    .as_ref()
                    .map(|message| (self.drive, message.clone())),
            })
            .map_err(|error| MachineError::degraded(error.to_string()));
        }
        if let Err(error) = self.refresh(cancel) {
            if cancel.is_cancelled() {
                return Ok(DaemonDriveBatchHits {
                    hits: Vec::new(),
                    degraded: None,
                });
            }
            return match query_published_drive_batch(
                self.drive,
                &self.sync_dir,
                request,
                scopes,
                cancel,
            ) {
                Ok(hits) => {
                    let message = format!(
                        "{}; served published cache for this drive instead",
                        error.message
                    );
                    self.mark_snapshot_only(message.clone());
                    Ok(DaemonDriveBatchHits {
                        hits,
                        degraded: Some((self.drive, message)),
                    })
                }
                Err(fallback_error) => Err(MachineError::degraded(format!(
                    "{}; published cache fallback also failed: {fallback_error}",
                    error.message
                ))),
            };
        }

        self.state
            .as_mut()
            .ok_or_else(|| MachineError::degraded(format!("Drive {} is not loaded", self.drive)))?
            .query_batch(request, scopes, cancel)
            .map(|hits| DaemonDriveBatchHits {
                hits,
                degraded: None,
            })
    }

    fn refresh(&mut self, cancel: &CancellationScope) -> Result<(), MachineError> {
        if !self.is_live_observed() {
            return Ok(());
        }
        if let Some(message) = self.degraded.clone() {
            return Err(MachineError::degraded(message));
        }

        if self.state.is_none() {
            self.loading = true;
            let paths = DriveArtifactInfo::new(&self.sync_dir, self.drive);
            let state = (|| -> eyre::Result<LiveDriveState> {
                paths.require_base_search_index()?;
                LiveDriveState::load(&self.sync_dir, paths, cancel)
            })()
            .map_err(|error| {
                let message = format!(
                    "Drive {} could not be loaded for live query: {error}",
                    self.drive
                );
                self.loading = false;
                self.degraded = Some(message.clone());
                MachineError::degraded(message)
            })?;
            self.loading = false;
            self.snapshot_only = None;
            self.state = Some(state);
        }

        let refresh_result = self
            .state
            .as_mut()
            .expect("drive should be loaded before refresh")
            .refresh(cancel);
        if let Err(error) = refresh_result {
            self.state = None;
            let message = format!(
                "Drive {} could not be refreshed for live query: {error}",
                self.drive
            );
            self.degraded = Some(message.clone());
            return Err(MachineError::degraded(message));
        }
        Ok(())
    }

    fn flush(&mut self, cancel: &CancellationScope) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        if !state.published_dirty() {
            return;
        }
        if let Err(error) = state.flush_published(cancel) {
            warn!(drive = %self.drive, error = %error, "Failed flushing live overlay during daemon shutdown/idle");
        }
    }

    fn mark_snapshot_only(&mut self, message: String) {
        self.snapshot_only = Some(message);
        self.degraded = None;
        self.loading = false;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "drive worker command handling is intentionally kept in one loop so state transitions stay visible"
)]
fn run_drive_worker(
    state: &mut DriveWorkerState,
    rx: &Receiver<DriveWorkerCommand>,
    status: &StdMutex<DriveWorkerStatusSnapshot>,
    cancellation_scope: &CancellationScope,
) {
    publish_drive_worker_status(state, status);
    loop {
        if cancellation_scope.is_cancelled() {
            state.flush(cancellation_scope);
            publish_drive_worker_status(state, status);
            break;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(DriveWorkerCommand::Query {
                query_plan,
                correlation_id,
                rpc_method,
                cancel,
                response,
            }) => {
                state.active_jobs += 1;
                state.loading = state.state.is_none() && state.degraded.is_none();
                publish_drive_worker_status(state, status);
                let span = tracing::info_span!(
                    "daemon_rpc",
                    correlation_id = %correlation_id,
                    rpc_method
                );
                let result = {
                    let _entered = span.enter();
                    if cancel.is_cancelled() {
                        Ok(DaemonDriveQueryRows {
                            rows: Vec::new(),
                            degraded: None,
                        })
                    } else {
                        std::panic::catch_unwind(AssertUnwindSafe(|| {
                            state.query_with_cancel(&query_plan, &cancel)
                        }))
                        .map_err(|payload| {
                            machine_error_from_panic("query request panicked", payload)
                        })
                        .and_then(|result| result)
                    }
                };
                state.active_jobs = state.active_jobs.saturating_sub(1);
                state.loading = false;
                publish_drive_worker_status(state, status);
                let _ = response.send(result);
            }
            Ok(DriveWorkerCommand::QueryBatch {
                request,
                scopes,
                correlation_id,
                rpc_method,
                cancel,
                response,
            }) => {
                state.active_jobs += 1;
                state.loading = state.state.is_none() && state.degraded.is_none();
                publish_drive_worker_status(state, status);
                let span = tracing::info_span!(
                    "daemon_rpc",
                    correlation_id = %correlation_id,
                    rpc_method
                );
                let result = {
                    let _entered = span.enter();
                    if cancel.is_cancelled() {
                        Ok(DaemonDriveBatchHits {
                            hits: Vec::new(),
                            degraded: None,
                        })
                    } else {
                        std::panic::catch_unwind(AssertUnwindSafe(|| {
                            state.query_batch_with_cancel(&request, &scopes, &cancel)
                        }))
                        .map_err(|payload| {
                            machine_error_from_panic("query_batch request panicked", payload)
                        })
                        .and_then(|result| result)
                    }
                };
                state.active_jobs = state.active_jobs.saturating_sub(1);
                state.loading = false;
                publish_drive_worker_status(state, status);
                let _ = response.send(result);
            }
            Ok(DriveWorkerCommand::Flush) => {
                state.flush(cancellation_scope);
                publish_drive_worker_status(state, status);
            }
            Ok(DriveWorkerCommand::Warm) => {
                if !state.is_live_observed() || state.snapshot_only.is_some() {
                    publish_drive_worker_status(state, status);
                    continue;
                }
                if state.state.is_none() && state.degraded.is_none() {
                    state.loading = true;
                    publish_drive_worker_status(state, status);
                }
                if let Err(error) = state.refresh(cancellation_scope) {
                    match published_drive_cache_available(state.drive, &state.sync_dir) {
                        Ok(true) => {
                            let message = format!(
                                "{}; served published cache for this drive instead",
                                error.message
                            );
                            state.mark_snapshot_only(message.clone());
                            warn!(
                                drive = %state.drive,
                                error = %message,
                                "Drive warmup fell back to published snapshot"
                            );
                        }
                        Ok(false) => {
                            warn!(
                                drive = %state.drive,
                                error = %error.message,
                                "Drive warmup failed and no published snapshot fallback is available"
                            );
                        }
                        Err(fallback_error) => {
                            warn!(
                                drive = %state.drive,
                                error = %error.message,
                                fallback_error = %fallback_error,
                                "Drive warmup failed while checking published snapshot fallback"
                            );
                        }
                    }
                }
                state.loading = false;
                publish_drive_worker_status(state, status);
            }
            Ok(DriveWorkerCommand::Stop)
            | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                state.flush(cancellation_scope);
                publish_drive_worker_status(state, status);
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if state.state.is_none() || state.degraded.is_some() {
                    publish_drive_worker_status(state, status);
                    continue;
                }
                if !state.is_live_observed() {
                    publish_drive_worker_status(state, status);
                    continue;
                }
                if let Err(error) = state.refresh(cancellation_scope) {
                    warn!(
                        drive = %state.drive,
                        error = %error.message,
                        "Drive refresh degraded; falling back to disk until next reload"
                    );
                }
                publish_drive_worker_status(state, status);
            }
        }
    }
}

fn publish_drive_worker_status(
    state: &DriveWorkerState,
    status: &StdMutex<DriveWorkerStatusSnapshot>,
) {
    if let Ok(mut snapshot) = status.lock() {
        *snapshot = DriveWorkerStatusSnapshot {
            loaded: state.state.is_some(),
            loading: state.loading,
            snapshot_only: state.snapshot_only.clone(),
            degraded: state.degraded.clone(),
            active_jobs: state.active_jobs,
        };
    }
}

impl DaemonWorker {
    fn start(
        config: &MachineConfig,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = DaemonRuntimeState::new(config, console_pid);
        let status = Arc::new(StdMutex::new(DaemonWorkerStatusSnapshot::default()));
        let drive_workers = Arc::new(StdMutex::new(FxHashMap::default()));
        let status_for_thread = Arc::clone(&status);
        let drive_workers_for_thread = Arc::clone(&drive_workers);
        let (worker_cancellation_token, worker) =
            cancellation_scope.with_async_child_scope(move |scope| async move {
                run_daemon_worker(
                    &mut state,
                    &rx,
                    &status_for_thread,
                    &drive_workers_for_thread,
                    &scope,
                );
                eyre::Ok(())
            });
        std::thread::Builder::new()
            .name("teamy-mft-daemon-worker".to_owned())
            .spawn(move || {
                let _ = futures::executor::block_on(worker);
            })
            .expect("failed to spawn daemon worker thread");
        Self {
            tx,
            status,
            drive_workers,
            sync_dir: config.sync_dir.clone().into_inner(),
            cancellation_token: worker_cancellation_token,
            cancellation_scope: cancellation_scope.clone(),
        }
    }

    async fn sync(
        &self,
        sync_plan: SyncPlan,
        correlation_id: CorrelationId,
        progress: SyncProgressReporter,
        cancel: CancellationScope,
    ) -> Result<(), MachineError> {
        cancel.bail_if_cancelled()?;
        let (response, rx) = oneshot::channel();
        self.tx
            .send(DaemonWorkerCommand::Sync {
                sync_plan,
                correlation_id,
                progress,
                cancel,
                response,
            })
            .map_err(|_send_error| MachineError::degraded("daemon worker stopped"))?;
        rx.await
            .map_err(|_recv_error| MachineError::degraded("daemon worker stopped"))?
    }

    fn snapshot(&self) -> DaemonWorkerStatusSnapshot {
        let mut snapshot = self
            .status
            .lock()
            .map_or_default(|snapshot| snapshot.clone());
        if let Ok(workers) = self.drive_workers.lock() {
            for (&drive, worker) in workers.iter() {
                let drive_status = worker.snapshot();
                if drive_status.loaded {
                    snapshot.loaded_drive_letters.push(drive);
                }
                if drive_status.loading {
                    snapshot.loading_drive_letters.push(drive);
                }
                if drive_status.snapshot_only.is_some() {
                    snapshot.snapshot_only_drive_letters.push(drive);
                }
                if let Some(message) = drive_status.degraded {
                    snapshot.degraded_drives.push(DegradedDriveStatus {
                        drive_letter: drive,
                        message,
                    });
                }
                snapshot.active_job_count += drive_status.active_jobs;
            }
        }
        snapshot.loaded_drive_letters.sort_unstable();
        snapshot.loaded_drive_letters.dedup();
        snapshot.loading_drive_letters.sort_unstable();
        snapshot.loading_drive_letters.dedup();
        snapshot.snapshot_only_drive_letters.sort_unstable();
        snapshot.snapshot_only_drive_letters.dedup();
        snapshot
    }

    fn flush(&self) {
        let _ = self.tx.send(DaemonWorkerCommand::Flush);
        if let Ok(workers) = self.drive_workers.lock() {
            for worker in workers.values() {
                worker.flush();
            }
        }
    }

    fn stop(&self) {
        self.cancellation_token
            .request_cancel("Daemon worker stop requested");
        let _ = self.tx.send(DaemonWorkerCommand::Stop);
        if let Ok(workers) = self.drive_workers.lock() {
            for worker in workers.values() {
                worker.stop();
            }
        }
    }
}

impl DaemonWorker {
    async fn query(
        &self,
        query_plan: QueryPlan,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
    ) -> Result<DaemonQueryOutcome, MachineError> {
        let mut rows = Vec::new();
        let mut queried_drives = 0usize;
        let mut degraded_drives = Vec::new();
        let scopes = resolve_query_scopes(&query_plan.r#in)
            .map_err(|error| MachineError::request_invalid(error.to_string()))?;
        let drive_letters = query_plan
            .drive_letter_pattern
            .into_drive_letters_for_scope_roots(scopes.iter().map(|scope| scope.root.as_path()))
            .map_err(|error| MachineError::request_invalid(error.to_string()))?;

        for &drive in &drive_letters {
            if cancel.is_cancelled() {
                tracing::warn!("Daemon query cancelled by client");
                break;
            }
            let mut per_drive_request = query_plan.clone();
            if let Some(limit) = query_plan.limit.get() {
                let Some(remaining) = limit.checked_sub(rows.len()) else {
                    break;
                };
                if remaining == 0 {
                    break;
                }
                per_drive_request.limit = QueryLimit::from(remaining);
            }

            match self
                .drive_worker(drive)
                .query(
                    per_drive_request,
                    correlation_id.clone(),
                    rpc_method,
                    cancel.clone(),
                )
                .await
            {
                Ok(drive_rows) => {
                    if let Some(degraded) = drive_rows.degraded {
                        degraded_drives.push(degraded);
                    }
                    queried_drives += 1;
                    rows.extend(drive_rows.rows);
                }
                Err(error) => degraded_drives.push((drive, error.message)),
            }
        }

        if queried_drives == 0 && !degraded_drives.is_empty() {
            return Err(MachineError::degraded(format_degraded_query_drives(
                &degraded_drives,
            )));
        }

        if !degraded_drives.is_empty() {
            warn!(
                queried_drives,
                degraded_drive_count = degraded_drives.len(),
                degraded_drives = %format_degraded_query_drives(&degraded_drives),
                "Daemon query used published snapshot fallback for some drives"
            );
        }

        Ok(DaemonQueryOutcome { rows })
    }

    async fn query_batch(
        &self,
        request: BatchLookupRequest,
        correlation_id: CorrelationId,
        rpc_method: &'static str,
        cancel: CancellationScope,
    ) -> Result<DaemonBatchOutcome, MachineError> {
        let mut hits = Vec::new();
        let mut queried_drives = 0usize;
        let mut degraded_drives = Vec::new();
        let scopes = resolve_query_scopes(&request.r#in)
            .map_err(|error| MachineError::request_invalid(error.to_string()))?;
        let drive_letters = request
            .drive_letter_pattern
            .into_drive_letters_for_scope_roots(scopes.iter().map(|scope| scope.root.as_path()))
            .map_err(|error| MachineError::request_invalid(error.to_string()))?;

        for &drive in &drive_letters {
            if cancel.is_cancelled() {
                tracing::warn!("Daemon batch lookup cancelled by client");
                break;
            }
            match self
                .drive_worker(drive)
                .query_batch(
                    request.clone(),
                    scopes.clone(),
                    correlation_id.clone(),
                    rpc_method,
                    cancel.clone(),
                )
                .await
            {
                Ok(drive_hits) => {
                    if let Some(degraded) = drive_hits.degraded {
                        degraded_drives.push(degraded);
                    }
                    queried_drives += 1;
                    hits.extend(drive_hits.hits);
                }
                Err(error) => degraded_drives.push((drive, error.message)),
            }
        }

        if queried_drives == 0 && !degraded_drives.is_empty() {
            return Err(MachineError::degraded(format_degraded_query_drives(
                &degraded_drives,
            )));
        }

        if !degraded_drives.is_empty() {
            warn!(
                queried_drives,
                degraded_drive_count = degraded_drives.len(),
                degraded_drives = %format_degraded_query_drives(&degraded_drives),
                "Daemon batch lookup used published snapshot fallback for some drives"
            );
        }

        Ok(DaemonBatchOutcome { hits })
    }

    fn drive_worker(&self, drive: DriveLetter) -> DriveWorker {
        let mut workers = self
            .drive_workers
            .lock()
            .expect("drive worker registry poisoned");
        workers
            .entry(drive)
            .or_insert_with(|| {
                DriveWorker::start(
                    drive,
                    self.sync_dir.clone(),
                    DriveWorkerRuntimeMode::LiveObserved,
                    &self.cancellation_scope,
                )
            })
            .clone()
    }
}

fn run_daemon_worker(
    state: &mut DaemonRuntimeState,
    rx: &Receiver<DaemonWorkerCommand>,
    status: &StdMutex<DaemonWorkerStatusSnapshot>,
    drive_workers: &StdMutex<FxHashMap<DriveLetter, DriveWorker>>,
    cancellation_scope: &CancellationScope,
) {
    publish_worker_status(state, status);
    loop {
        if cancellation_scope.is_cancelled() {
            state.flush_dirty_drives(cancellation_scope);
            publish_worker_status(state, status);
            break;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(DaemonWorkerCommand::Sync {
                sync_plan,
                correlation_id,
                progress,
                cancel,
                response,
            }) => {
                if let Err(error) = cancel.bail_if_cancelled() {
                    let _ = response.send(Err(error.into()));
                    continue;
                }
                state.active_jobs += 1;
                publish_worker_status(state, status);
                if sync_plan.path.is_none() {
                    let drive_letters =
                        match sync_plan.drive_letter_pattern.clone().into_drive_letters() {
                            Ok(drive_letters) => drive_letters,
                            Err(error) => {
                                state.active_jobs = state.active_jobs.saturating_sub(1);
                                publish_worker_status(state, status);
                                let _ =
                                    response.send(Err(MachineError::degraded(error.to_string())));
                                continue;
                            }
                        };
                    if let Ok(mut workers) = drive_workers.lock() {
                        for drive in &drive_letters {
                            if let Some(worker) = workers.remove(drive) {
                                worker.stop();
                            }
                        }
                    }
                }
                let span = tracing::info_span!(
                    "daemon_rpc",
                    correlation_id = %correlation_id,
                    rpc_method = "sync"
                );
                let result = {
                    let _entered = span.enter();
                    run_daemon_worker_sync(state, sync_plan, &progress, &cancel).or_else(|error| {
                        cancel.bail_if_cancelled()?;
                        Err(error)
                    })
                };
                state.active_jobs = state.active_jobs.saturating_sub(1);
                publish_worker_status(state, status);
                let _ = response.send(result);
            }
            Ok(DaemonWorkerCommand::Flush) => {
                state.flush_dirty_drives(cancellation_scope);
                if let Ok(workers) = drive_workers.lock() {
                    for worker in workers.values() {
                        worker.flush();
                    }
                }
                publish_worker_status(state, status);
            }
            Ok(DaemonWorkerCommand::Stop)
            | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                state.flush_dirty_drives(cancellation_scope);
                if let Ok(workers) = drive_workers.lock() {
                    for worker in workers.values() {
                        worker.stop();
                    }
                }
                publish_worker_status(state, status);
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if cancellation_scope.is_cancelled() {
                    state.flush_dirty_drives(cancellation_scope);
                    publish_worker_status(state, status);
                    break;
                }
                state.refresh_loaded_drives(cancellation_scope);
                warm_next_drive_worker(state, drive_workers, cancellation_scope);
                publish_worker_status(state, status);
            }
        }
    }
}

fn warm_next_drive_worker(
    state: &mut DaemonRuntimeState,
    drive_workers: &StdMutex<FxHashMap<DriveLetter, DriveWorker>>,
    cancellation_scope: &CancellationScope,
) {
    if state.warm_drive_letters.is_empty() {
        return;
    }
    if Instant::now() < state.warm_not_before {
        return;
    }

    for _ in 0..state.warm_drive_letters.len() {
        let index = state.next_warm_drive_index % state.warm_drive_letters.len();
        state.next_warm_drive_index = state.next_warm_drive_index.wrapping_add(1);
        let drive = state.warm_drive_letters[index];
        let Ok(mut workers) = drive_workers.lock() else {
            return;
        };
        if workers.values().any(|worker| {
            let snapshot = worker.snapshot();
            snapshot.loading || snapshot.active_jobs > 0
        }) {
            return;
        }
        let worker = workers
            .entry(drive)
            .or_insert_with(|| {
                DriveWorker::start(
                    drive,
                    state.sync_dir.clone(),
                    DriveWorkerRuntimeMode::LiveObserved,
                    cancellation_scope,
                )
            })
            .clone();
        drop(workers);

        let snapshot = worker.snapshot();
        if snapshot.loading
            || snapshot.active_jobs > 0
            || snapshot.degraded.is_some()
            || snapshot.snapshot_only.is_some()
        {
            continue;
        }
        worker.warm();
        break;
    }
}

fn publish_worker_status(
    state: &DaemonRuntimeState,
    status: &StdMutex<DaemonWorkerStatusSnapshot>,
) {
    if let Ok(mut snapshot) = status.lock() {
        *snapshot = DaemonWorkerStatusSnapshot {
            loaded_drive_letters: state.drives.keys().copied().collect(),
            loading_drive_letters: state.loading.keys().copied().collect(),
            snapshot_only_drive_letters: Vec::new(),
            degraded_drives: state
                .degraded
                .iter()
                .map(|(&drive_letter, message)| DegradedDriveStatus {
                    drive_letter,
                    message: message.clone(),
                })
                .collect(),
            active_job_count: state.active_jobs,
        };
    }
}

fn run_daemon_worker_sync(
    state: &mut DaemonRuntimeState,
    request: SyncPlan,
    progress: &SyncProgressReporter,
    cancel: &CancellationScope,
) -> Result<(), MachineError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| MachineError::degraded(error.to_string()))?;
    runtime.block_on(state.sync(request, progress, cancel))
}

fn query_published_drive(
    drive: DriveLetter,
    sync_dir: &std::path::Path,
    request: &QueryPlan,
) -> eyre::Result<Vec<QueryResultRow>> {
    let query_plan = request.clone();
    let filter = QueryRowFilter::new(request)?;
    let limit = request.limit.get();
    let mut rows = Vec::with_capacity(limit.unwrap_or_default());

    visit_drive_search_index_rows(
        drive,
        sync_dir,
        &query_plan,
        filter.scopes(),
        request.include_deleted,
        request.only_deleted,
        |row| {
            if let Some(row) = filter.classify_and_match(row) {
                rows.push(row);
            }
            Ok(if limit.is_none_or(|limit| rows.len() < limit) {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            })
        },
    )?;

    Ok(rows)
}

fn query_published_drive_batch(
    drive: DriveLetter,
    sync_dir: &std::path::Path,
    request: &BatchLookupRequest,
    scopes: &[QueryScope],
    cancel: &CancellationScope,
) -> eyre::Result<Vec<BatchLookupHit>> {
    let mut hits = Vec::new();
    let _ = visit_drive_batch_lookup_hits(drive, sync_dir, request, scopes, Some(cancel), |hit| {
        hits.push(hit);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(hits)
}

fn published_drive_cache_available(
    drive: DriveLetter,
    sync_dir: &std::path::Path,
) -> eyre::Result<bool> {
    let paths = DriveArtifactInfo::new(sync_dir, drive);
    Ok(std::fs::metadata(&paths.base_index_path)
        .map(|metadata| metadata.is_file())
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(false),
            _ => Err(error),
        })?)
}

fn collect_warm_drive_letters(sync_dir: &std::path::Path) -> Vec<DriveLetter> {
    crate::machine::status::collect_published_drive_summaries(
        sync_dir,
        &crate::windows_utils::storage::DriveLetterPattern("*".to_owned()),
    )
    .map_or_default(|summaries| {
        summaries
            .into_iter()
            .filter(|summary| summary.base_index_path.is_file())
            .map(|summary| summary.drive_letter)
            .collect()
    })
}

impl DaemonRuntimeState {
    fn new(config: &MachineConfig, console_pid: Option<u32>) -> Self {
        Self {
            owner_sid: config.owner_sid.clone(),
            sync_dir: config.sync_dir.clone().into_inner(),
            console_pid,
            drives: FxHashMap::default(),
            degraded: FxHashMap::default(),
            loading: FxHashMap::default(),
            active_jobs: 0,
            warm_drive_letters: collect_warm_drive_letters(config.sync_dir.as_path()),
            next_warm_drive_index: 0,
            warm_not_before: Instant::now() + Duration::from_secs(10),
        }
    }

    async fn sync(
        &mut self,
        request: SyncPlan,
        progress: &SyncProgressReporter,
        cancel: &CancellationScope,
    ) -> Result<(), MachineError> {
        cancel.bail_if_cancelled()?;
        self.flush_dirty_drives(cancel);
        cancel.bail_if_cancelled()?;
        crate::machine::security::restrict_path_to_owner(&self.sync_dir, &self.owner_sid)
            .map_err(|error| MachineError::degraded(error.to_string()))?;
        cancel.bail_if_cancelled()?;
        if request.recursive && request.path.is_none() {
            return Err(MachineError::degraded(String::from(
                "`--recursive` requires a target path",
            )));
        }
        if let Some(path) = request.path.as_deref() {
            if request.recursive {
                info!(path, "daemon recursive path sync request starting");
                let drive =
                    crate::sync::sync_path_recursively_into_published_overlay(&self.sync_dir, path)
                        .map_err(|error| MachineError::degraded(error.to_string()))?;
                debug!(drive = %drive, path, "Machine-managed recursive path sync completed");
            } else {
                info!(path, "daemon path sync request starting");
                let drive = crate::sync::sync_path_into_published_overlay(&self.sync_dir, path)
                    .map_err(|error| MachineError::degraded(error.to_string()))?;
                debug!(drive = %drive, path, "Machine-managed path sync completed");
            }
        } else {
            let drive_letters = request
                .drive_letter_pattern
                .clone()
                .into_drive_letters()
                .map_err(|error| MachineError::degraded(error.to_string()))?;
            info!(
                drives = ?drive_letters,
                if_exists = ?request.if_exists,
                "daemon sync request starting"
            );
            repair_published_drive_permissions(&self.sync_dir, &self.owner_sid, &drive_letters)
                .map_err(|error| MachineError::degraded(error.to_string()))?;
            let sync_result = SyncRequest {
                sync_dir: self.sync_dir.clone(),
                drive_letters,
                if_exists: request.if_exists,
                parallel: request.parallel,
                console_pid: self.console_pid,
            }
            .execute_with_progress(progress, true, cancel)
            .await
            .map_err(|error| MachineError::degraded(error.to_string()))?;

            debug!(
                synced_drives = ?sync_result.synced_drives,
                live_drives = ?sync_result.live_drives,
                skipped_drives = ?sync_result.skipped_drives,
                "Machine-managed sync completed"
            );

            for &drive in &sync_result.synced_drives {
                self.drives.remove(&drive);
                self.degraded.remove(&drive);
            }
            self.replay_live_drives_after_sync(&sync_result.live_drives, progress, cancel)?;
        }

        Ok(())
    }

    fn replay_live_drives_after_sync(
        &mut self,
        live_drives: &[DriveLetter],
        progress: &SyncProgressReporter,
        cancel: &CancellationScope,
    ) -> Result<(), MachineError> {
        for &drive in live_drives {
            cancel.bail_if_cancelled()?;
            let start = Instant::now();
            progress.emit_phase(
                drive,
                SyncDrivePhase::ReplayingUsn,
                Some(String::from("catching up USN journal")),
            );
            info!(%drive, "Replaying USN journal changes since the cached snapshot");
            if let Err(error) = self.refresh_drive(drive, cancel) {
                progress.emit_phase(drive, SyncDrivePhase::Failed, Some(error.message.clone()));
                return Err(error);
            }
            info!(
                %drive,
                elapsed_ms = start.elapsed().as_millis(),
                "USN journal replay finished"
            );
            progress.emit_phase(
                drive,
                SyncDrivePhase::ReplayingUsn,
                Some(String::from("flushing live overlay")),
            );
            if let Err(error) = self
                .drive_mut(drive)?
                .flush_published(cancel)
                .map_err(|error| MachineError::degraded(error.to_string()))
            {
                progress.emit_phase(drive, SyncDrivePhase::Failed, Some(error.message.clone()));
                return Err(error);
            }
            progress.emit_phase(drive, SyncDrivePhase::Completed, None);
        }
        Ok(())
    }

    fn refresh_loaded_drives(&mut self, cancel: &CancellationScope) {
        let drives = self.drives.keys().copied().collect::<Vec<_>>();
        for drive in drives {
            if let Err(error) = self.refresh_drive(drive, cancel) {
                warn!(drive = %drive, error = %error.message, "Drive refresh degraded; falling back to disk until next reload");
            }
        }
    }

    fn flush_dirty_drives(&mut self, cancel: &CancellationScope) {
        for (&drive, state) in &mut self.drives {
            if !state.published_dirty() {
                continue;
            }
            if let Err(error) = state.flush_published(cancel) {
                warn!(drive = %drive, error = %error, "Failed flushing live overlay during daemon shutdown/idle");
            }
        }
    }

    fn refresh_drive(
        &mut self,
        drive: DriveLetter,
        cancel: &CancellationScope,
    ) -> Result<(), MachineError> {
        cancel.bail_if_cancelled()?;
        if let Some(message) = self.degraded.get(&drive).cloned() {
            return Err(MachineError::degraded(message));
        }

        if !self.drives.contains_key(&drive) {
            self.loading.insert(drive, "loading".to_owned());
            let state = self.load_drive_state(drive, cancel);
            self.loading.remove(&drive);
            let state = state.or_else(|error| {
                cancel.bail_if_cancelled()?;
                let message = format!("Drive {drive} could not be loaded for live query: {error}");
                self.degraded.insert(drive, message.clone());
                Err(MachineError::degraded(message))
            })?;
            self.drives.insert(drive, state);
        }

        let refresh_result = self
            .drives
            .get_mut(&drive)
            .expect("drive should be loaded before refresh")
            .refresh(cancel);
        if let Err(error) = refresh_result {
            self.drives.remove(&drive);
            cancel.bail_if_cancelled()?;
            let message = error.to_string();
            let message = format!("Drive {drive} could not be refreshed for live query: {message}");
            self.degraded.insert(drive, message.clone());
            return Err(MachineError::degraded(message));
        }
        Ok(())
    }

    fn drive_mut(&mut self, drive: DriveLetter) -> Result<&mut LiveDriveState, MachineError> {
        self.drives
            .get_mut(&drive)
            .ok_or_else(|| MachineError::degraded(format!("Drive {drive} is not loaded")))
    }

    fn load_drive_state(
        &self,
        drive: DriveLetter,
        cancel: &CancellationScope,
    ) -> eyre::Result<LiveDriveState> {
        let paths = DriveArtifactInfo::new(&self.sync_dir, drive);
        paths.require_base_search_index()?;
        LiveDriveState::load(&self.sync_dir, paths, cancel)
    }
}

fn format_degraded_query_drives(degraded_drives: &[(DriveLetter, String)]) -> String {
    degraded_drives
        .iter()
        .map(|(drive, message)| format!("{drive}: {message}"))
        .collect::<Vec<_>>()
        .join("; ")
}

impl MachineDaemonService {
    fn new(
        config: MachineConfig,
        console_pid: Option<u32>,
        cancellation_scope: CancellationScope,
    ) -> Self {
        let worker = DaemonWorker::start(&config, console_pid, &cancellation_scope);
        Self {
            config,
            worker,
            cancellation_scope,
            update_lock: Arc::new(Mutex::new(())),
        }
    }

    async fn run_query_in_span(
        &self,
        query_plan: QueryPlan,
        correlation_id: &CorrelationId,
    ) -> Result<Vec<crate::query::QueryResultRow>, MachineError> {
        let worker = self.worker.clone();

        let query_plan_for_body = query_plan.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "query"
        );
        let (_, request) = self.cancellation_scope.with_async_child_scope(
            |request_cancellation_token| async move {
                let result: Result<_, MachineError> = async {
                    tracing::info!(
                        query_groups = query_plan_for_body.query.groups().len(),
                        drive_pattern = %query_plan_for_body.drive_letter_pattern,
                        limit = ?query_plan_for_body.limit,
                        "Running daemon query"
                    );
                    match worker
                        .query(
                            query_plan_for_body,
                            correlation_id.clone(),
                            "query",
                            request_cancellation_token,
                        )
                        .await
                    {
                        Ok(outcome) => {
                            tracing::info!(
                                matched_rows = outcome.rows.len(),
                                "Daemon query completed"
                            );
                            Ok(outcome.rows)
                        }
                        Err(error) => {
                            tracing::warn!(error = %error.message, "Daemon query degraded");
                            Err(error)
                        }
                    }
                }
                .await;
                eyre::Ok(result)
            },
        );
        request
            .instrument(span)
            .await
            .map_err(|error| MachineError::degraded(error.to_string()))?
    }

    async fn run_query_stream_in_span(
        &self,
        query_plan: QueryPlan,
        rows: &vox::Tx<QueryResultRow>,
        cancel: &mut vox::Rx<u8>,
        correlation_id: &CorrelationId,
    ) -> Result<(), MachineError> {
        let worker = self.worker.clone();
        let query_plan_for_body = query_plan.clone();

        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "query_stream"
        );
        let (_, request) = self.cancellation_scope.with_async_child_scope(|request_cancellation_token| async move {
            let result: Result<_, MachineError> = async {
            let cancellation_token_for_watcher = request_cancellation_token.clone();
            tracing::info!(
                query_groups = query_plan_for_body.query.groups().len(),
                drive_pattern = %query_plan_for_body.drive_letter_pattern,
                limit = ?query_plan_for_body.limit,
                "Running daemon streamed query"
            );
            let mut emitted_rows = 0usize;
            let query = worker.query(
                query_plan_for_body.clone(),
                correlation_id.clone(),
                "query_stream",
                request_cancellation_token.clone(),
            );
            tokio::pin!(query);
            let outcome = loop {
                tokio::select! {
                    response = &mut query => break response?,
                    cancel_result = cancel.recv() => {
                        match cancel_result {
                            Ok(Some(_) | None) => {
                                cancellation_token_for_watcher
                                    .request_cancel("Daemon query stream cancelled by client");
                                tracing::warn!("Daemon query stream cancelled by client");
                                return Ok(());
                            }
                            Err(error) => {
                                tracing::debug!(error = %error, "Daemon query cancel channel failed");
                            }
                        }
                    }
                }
            };
            for row in outcome.rows {
                if request_cancellation_token.is_cancelled() {
                    tracing::warn!("Daemon query stream cancelled");
                    return Ok(());
                }
                if query_stream_cancelled(cancel).await {
                    request_cancellation_token
                        .request_cancel("Daemon query stream cancelled by client");
                    tracing::warn!("Daemon query stream cancelled by client");
                    return Ok(());
                }
                if query_plan_for_body
                    .limit
                    .is_some_and(|limit| emitted_rows >= limit)
                {
                    break;
                }
                if rows.send(row).await.is_err() {
                    return Ok(());
                }
                emitted_rows += 1;
            }
            tracing::info!(matched_rows = emitted_rows, "Daemon query stream completed");
            Ok(())
            }.await;
            eyre::Ok(result)
        });
        request
            .instrument(span)
            .await
            .map_err(|error| MachineError::degraded(error.to_string()))?
    }

    async fn run_query_batch_stream_in_span(
        &self,
        request: BatchLookupRequest,
        hits: &vox::Tx<BatchLookupHit>,
        cancel: &mut vox::Rx<u8>,
        correlation_id: &CorrelationId,
    ) -> Result<(), MachineError> {
        let worker = self.worker.clone();
        let request_for_body = request.clone();

        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "query_batch"
        );
        let (_, task) = self.cancellation_scope.with_async_child_scope(|request_cancellation_token| async move {
            let result: Result<_, MachineError> = async {
                let cancellation_token_for_watcher = request_cancellation_token.clone();
                tracing::info!(
                    needles = request_for_body.needles.len(),
                    mode = %request_for_body.mode,
                    drive_pattern = %request_for_body.drive_letter_pattern,
                    "Running daemon streamed batch lookup"
                );
                let mut emitted_hits = 0usize;
                let batch = worker.query_batch(
                    request_for_body,
                    correlation_id.clone(),
                    "query_batch",
                    request_cancellation_token.clone(),
                );
                tokio::pin!(batch);
                let outcome = loop {
                    tokio::select! {
                        response = &mut batch => break response?,
                        cancel_result = cancel.recv() => {
                            match cancel_result {
                                Ok(Some(_) | None) => {
                                    cancellation_token_for_watcher
                                        .request_cancel("Daemon batch lookup cancelled by client");
                                    tracing::warn!("Daemon batch lookup cancelled by client");
                                    return Ok(());
                                }
                                Err(error) => {
                                    tracing::debug!(error = %error, "Daemon batch lookup cancel channel failed");
                                }
                            }
                        }
                    }
                };
                for hit in outcome.hits {
                    if request_cancellation_token.is_cancelled() {
                        tracing::warn!("Daemon batch lookup cancelled");
                        return Ok(());
                    }
                    if query_stream_cancelled(cancel).await {
                        request_cancellation_token
                            .request_cancel("Daemon batch lookup cancelled by client");
                        tracing::warn!("Daemon batch lookup cancelled by client");
                        return Ok(());
                    }
                    if hits.send(hit).await.is_err() {
                        return Ok(());
                    }
                    emitted_hits += 1;
                }
                tracing::info!(matched_hits = emitted_hits, "Daemon batch lookup completed");
                Ok(())
            }.await;
            eyre::Ok(result)
        });
        task.instrument(span)
            .await
            .map_err(|error| MachineError::degraded(error.to_string()))?
    }
}

async fn query_stream_cancelled(cancel: &mut vox::Rx<u8>) -> bool {
    tokio::select! {
        cancel_result = cancel.recv() => {
            match cancel_result {
                Ok(Some(_) | None) => true,
                Err(error) => {
                    tracing::debug!(error = %error, "Daemon query cancel channel failed");
                    false
                }
            }
        }
        () = tokio::time::sleep(Duration::ZERO) => false,
    }
}

fn next_correlation_id(method: &str) -> CorrelationId {
    let _ = method;
    CorrelationId::new()
}

fn repair_published_drive_permissions(
    sync_dir: &std::path::Path,
    owner_sid: &str,
    drive_letters: &[DriveLetter],
) -> eyre::Result<()> {
    for &drive in drive_letters {
        let paths = DriveArtifactInfo::new(sync_dir, drive);
        for artifact_path in [
            &paths.mft_path,
            &paths.base_index_path,
            &paths.overlay_index_path,
            &paths.checkpoint_path,
        ] {
            if !artifact_path.exists() {
                continue;
            }
            crate::machine::security::restrict_path_to_owner(artifact_path, owner_sid)?;
        }
    }
    Ok(())
}

impl MachineDaemonRpc for MachineDaemonService {
    async fn ping(
        &self,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<PingResponse, MachineError> {
        let correlation_id = next_correlation_id("ping");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let service_name = self.config.service_name.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "ping"
        );
        let response = async move {
            tracing::info!(service_name = %service_name, "Daemon pong");
            Ok(PingResponse {
                service_name,
                build: crate::machine::ipc::DaemonBuildInfo {
                    app_version: String::from(crate::APP_SEMVER),
                    git_revision: String::from(crate::APP_GIT_REVISION),
                    build_unix_ms: crate::APP_BUILD_UNIX_MS.parse().unwrap_or(0),
                    rpc_compat_version: crate::DAEMON_RPC_COMPAT_VERSION,
                },
            })
        }
        .instrument(span)
        .await;
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn shutdown(
        &self,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<(), MachineError> {
        let correlation_id = next_correlation_id("shutdown");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let service_name = self.config.service_name.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "shutdown"
        );
        let response = async move {
            tracing::info!(service_name = %service_name, "Daemon shutdown requested");
            self.cancellation_scope
                .request_cancel("Daemon shutdown requested");
            if let Some(handle) = current_service_status_handle() {
                let _ = set_service_status(handle, SERVICE_STOP_PENDING);
            }
            Ok(())
        }
        .instrument(span)
        .await;
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn query(
        &self,
        query_plan: QueryPlan,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<RpcQueryResponse, MachineError> {
        let correlation_id = next_correlation_id("query");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let response = self
            .run_query_in_span(query_plan, &correlation_id)
            .await
            .map(|rows| RpcQueryResponse {
                correlation_id: correlation_id.clone(),
                rows,
            });
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn query_stream(
        &self,
        query_plan: QueryPlan,
        rows: vox::Tx<QueryResultRow>,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
        mut cancel: vox::Rx<u8>,
    ) -> Result<CorrelationId, MachineError> {
        let correlation_id = next_correlation_id("query");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let response = self
            .run_query_stream_in_span(query_plan, &rows, &mut cancel, &correlation_id)
            .await;
        match response {
            Ok(()) => {
                let _ = rows.close(Vec::default().into()).await;
                stop_log_forwarder(log_forwarder).await;
                Ok(correlation_id)
            }
            Err(error) => {
                let _ = rows.close(Vec::default().into()).await;
                stop_log_forwarder(log_forwarder).await;
                Err(error)
            }
        }
    }

    async fn query_batch(
        &self,
        request: BatchLookupRequest,
        hits: vox::Tx<BatchLookupHit>,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
        mut cancel: vox::Rx<u8>,
    ) -> Result<CorrelationId, MachineError> {
        let correlation_id = next_correlation_id("query_batch");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let response = self
            .run_query_batch_stream_in_span(request, &hits, &mut cancel, &correlation_id)
            .await;
        match response {
            Ok(()) => {
                let _ = hits.close(Vec::default().into()).await;
                stop_log_forwarder(log_forwarder).await;
                Ok(correlation_id)
            }
            Err(error) => {
                let _ = hits.close(Vec::default().into()).await;
                stop_log_forwarder(log_forwarder).await;
                Err(error)
            }
        }
    }

    async fn sync(
        &self,
        sync_plan: SyncPlan,
        progress: vox::Tx<SyncProgressEvent>,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
        mut cancel: vox::Rx<u8>,
    ) -> Result<(), MachineError> {
        let correlation_id = next_correlation_id("sync");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let (progress_tx, mut progress_rx) =
            tokio::sync::mpsc::unbounded_channel::<SyncProgressEvent>();
        let progress_forwarder = tokio::spawn(async move {
            while let Some(event) = progress_rx.recv().await {
                if progress.send(event).await.is_err() {
                    break;
                }
            }
            let _ = progress.close(Vec::default().into()).await;
        });
        let progress_reporter = SyncProgressReporter::new(move |event| {
            let _ = progress_tx.send(event);
        });
        let worker = self.worker.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "sync"
        );
        let (_, request) =
            self.cancellation_scope
                .with_async_child_scope(|request_cancel| async move {
                    if let Some(path) = sync_plan.path.as_deref() {
                        if sync_plan.recursive {
                            tracing::info!(path, "Starting daemon recursive path sync");
                        } else {
                            tracing::info!(path, "Starting daemon path sync");
                        }
                    } else {
                        let drive_count = sync_plan
                            .drive_letter_pattern
                            .clone()
                            .into_drive_letters()
                            .map_err(|error| MachineError::degraded(error.to_string()))?
                            .len();
                        tracing::info!(
                            drive_count,
                            if_exists = ?sync_plan.if_exists,
                            "Starting daemon sync"
                        );
                    }
                    let sync = worker.sync(
                        sync_plan.clone(),
                        correlation_id,
                        progress_reporter,
                        request_cancel.clone(),
                    );
                    tokio::pin!(sync);
                    let result = tokio::select! {
                        biased;
                        response = &mut sync => response,
                        signal = cancel.recv() => {
                            let reason = match signal {
                                Ok(Some(_)) => "Daemon sync cancelled by client",
                                Ok(None) | Err(_) => "Daemon sync client disconnected",
                            };
                            request_cancel.request_cancel(reason);
                            tracing::info!(%reason, "Stopping daemon sync");
                            sync.await
                        }
                    };
                    match result {
                        Ok(()) => {
                            if let Some(path) = sync_plan.path.as_deref() {
                                if sync_plan.recursive {
                                    tracing::info!(path, "Daemon recursive path sync completed");
                                } else {
                                    tracing::info!(path, "Daemon path sync completed");
                                }
                            } else {
                                let drive_count = sync_plan
                                    .drive_letter_pattern
                                    .clone()
                                    .into_drive_letters()
                                    .map_err(|error| MachineError::degraded(error.to_string()))?
                                    .len();
                                tracing::info!(drive_count, "Daemon sync completed");
                            }
                            Ok(())
                        }
                        Err(error) if error.kind == MachineErrorKind::Cancelled => {
                            tracing::info!(reason = %error.message, "Daemon sync stopped");
                            Err(error)
                        }
                        Err(error) => {
                            tracing::warn!(error = %error.message, "Daemon sync degraded");
                            Err(error)
                        }
                    }
                });
        let response = request.instrument(span).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), progress_forwarder).await;
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn status(
        &self,
        status_request: StatusRequest,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<StatusResponse, MachineError> {
        let correlation_id = next_correlation_id("status");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let worker = self.worker.clone();
        let config = self.config.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "status"
        );
        let response = async move {
            let buffered_log_count = daemon_log_hub().len();
            let snapshot = worker.snapshot();
            let published_drives = collect_published_drive_summaries_for_letters(
                &config.sync_dir,
                &status_request.drive_letters,
            )
            .unwrap_or_default()
            .into_iter()
            .map(|drive| crate::machine::ipc::PublishedDriveStatus {
                drive_letter: drive.drive_letter,
                mft_path: drive.mft_path.display().to_string(),
                mft_modified_at_unix_ms: drive.mft_modified_at.map(system_time_to_unix_ms),
                base_index_path: drive.base_index_path.display().to_string(),
                base_index_modified_at_unix_ms: drive
                    .base_index_modified_at
                    .map(system_time_to_unix_ms),
                overlay_index_path: drive.overlay_index_path.display().to_string(),
                overlay_index_modified_at_unix_ms: drive
                    .overlay_index_modified_at
                    .map(system_time_to_unix_ms),
                checkpoint_path: drive.checkpoint_path.display().to_string(),
                checkpoint_modified_at_unix_ms: drive
                    .checkpoint_modified_at
                    .map(system_time_to_unix_ms),
                snapshot_usn: drive
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.snapshot_usn),
                last_usn: drive
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.last_usn),
                journal_id: drive
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.journal_id),
                warning: drive.warning,
            })
            .collect();
            let status = StatusResponse {
                sync_dir: config.sync_dir.display().to_string(),
                owner_sid: config.owner_sid.clone(),
                loaded_drive_letters: snapshot.loaded_drive_letters,
                loading_drive_letters: snapshot.loading_drive_letters,
                snapshot_only_drive_letters: snapshot.snapshot_only_drive_letters,
                degraded_drives: snapshot.degraded_drives,
                active_job_count: snapshot.active_job_count,
                buffered_log_count,
                published_drives,
            };
            tracing::debug!(
                loaded_drive_count = status.loaded_drive_letters.len(),
                snapshot_only_drive_count = status.snapshot_only_drive_letters.len(),
                degraded_drive_count = status.degraded_drives.len(),
                buffered_log_count = status.buffered_log_count,
                "Collected daemon status"
            );
            Ok(status)
        }
        .instrument(span)
        .await;
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn query_usn_journal(
        &self,
        usn_journal_request: crate::machine::ipc::UsnJournalRequest,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<crate::machine::ipc::UsnJournalStatus, MachineError> {
        let correlation_id = next_correlation_id("query_usn_journal");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "query_usn_journal",
            drive = %usn_journal_request.drive_letter
        );
        let response = async move {
            tracing::info!(
                drive = %usn_journal_request.drive_letter,
                "Querying USN journal status"
            );
            crate::machine::usn::query_journal_status(usn_journal_request.drive_letter)
                .map_err(|error| MachineError::degraded(error.to_string()))
        }
        .instrument(span)
        .await;
        stop_log_forwarder(log_forwarder).await;
        response
    }

    async fn stream_logs(
        &self,
        log_stream_request: LogStreamRequest,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
        mut cancel: vox::Rx<u8>,
    ) -> Result<(), MachineError> {
        tracing::info!(
            replay_recent = log_stream_request.replay_recent,
            follow = log_stream_request.follow,
            "Attaching daemon log stream"
        );
        if log_stream_request.replay_recent {
            for event in daemon_log_hub().snapshot() {
                if logs
                    .send(crate::machine::daemon_log::DaemonLogWireEvent::from(&event))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        }

        if log_stream_request.follow {
            let mut live_rx = daemon_log_hub().subscribe();
            loop {
                if self.cancellation_scope.is_cancelled() {
                    let _ = logs
                        .send(crate::machine::daemon_log::DaemonLogWireEvent {
                            timestamp_unix_ms: crate::machine::config::current_unix_ms(),
                            level: crate::machine::daemon_log::DaemonLogLevel::Info,
                            target: module_path!().to_owned(),
                            file: Some(file!().to_owned()),
                            line: Some(line!()),
                            message:
                                "Daemon log stream closing because daemon shutdown was requested"
                                    .to_owned(),
                            request_id: 0,
                            method: "global".to_owned(),
                            correlation_id: None,
                            spans: Vec::new(),
                            fields: Vec::new(),
                        })
                        .await;
                    break;
                }
                tokio::select! {
                    cancel_result = cancel.recv() => {
                        match cancel_result {
                            Ok(Some(_) | None) => break,
                            Err(error) => {
                                tracing::warn!(error = %error, "Daemon log stream cancel channel failed");
                                break;
                            }
                        }
                    }
                    live_result = live_rx.recv() => {
                        match live_result {
                            Ok(event) => {
                                if logs
                                    .send(crate::machine::daemon_log::DaemonLogWireEvent::from(&event))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(
                                    skipped,
                                    "Daemon log stream subscriber lagged behind live daemon logs"
                                );
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }

        let _ = logs.close(Vec::default().into()).await;
        Ok(())
    }

    async fn apply_signed_update(
        &self,
        request: ApplySignedUpdateRequest,
        logs: vox::Tx<crate::machine::daemon_log::DaemonLogWireEvent>,
    ) -> Result<ApplySignedUpdateResponse, MachineError> {
        let correlation_id = next_correlation_id("apply_signed_update");
        let log_forwarder = spawn_correlation_log_forwarder(correlation_id.clone(), logs);
        let config = self.config.clone();
        let update_lock = Arc::clone(&self.update_lock);
        let cancellation_scope = self.cancellation_scope.clone();
        let span = tracing::info_span!(
            "daemon_rpc",
            correlation_id = %correlation_id,
            rpc_method = "apply_signed_update"
        );
        let response = async move {
            let _guard = update_lock.lock().await;
            let result = tokio::task::spawn_blocking(move || {
                crate::machine::update::apply_signed_update::apply_signed_update(&config, &request)
            })
            .await
            .map_err(|error| {
                MachineError::degraded(format!("Signed update worker task failed: {error}"))
            })?
            .map_err(|error| MachineError::request_invalid(error.to_string()))?;

            tracing::info!(
                staged_sha256 = %result.staged_sha256,
                signer_sha256 = %result.signer_sha256,
                update_sequence = result.update_sequence,
                "Signed daemon update verified and swapped; initiating graceful service shutdown"
            );
            cancellation_scope.request_cancel("Daemon restarting to apply signed update");
            if let Some(handle) = current_service_status_handle() {
                let _ = set_service_status(handle, SERVICE_STOP_PENDING);
            }
            Ok(result)
        }
        .instrument(span)
        .await;
        stop_log_forwarder(log_forwarder).await;
        response
    }
}

fn system_time_to_unix_ms(value: std::time::SystemTime) -> u64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Unix milliseconds fit in u64 for practical system lifetimes"
    )]
    {
        value
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

impl MachineDaemonPipeAcceptor {
    fn bind(addr: String, owner_sid: String) -> eyre::Result<Self> {
        let server = create_named_pipe_server(&addr, &owner_sid, true)?;
        Ok(Self {
            addr,
            owner_sid,
            pending: Mutex::new(server),
        })
    }

    async fn accept(&self) -> eyre::Result<DaemonPipeLink> {
        let mut guard = self.pending.lock().await;
        guard.connect().await?;
        let next = create_named_pipe_server(&self.addr, &self.owner_sid, false)?;
        let connected = std::mem::replace(&mut *guard, next);
        drop(guard);
        let (reader, writer) = tokio::io::split(connected);
        Ok(vox_stream::StreamLink::new(
            Box::new(reader),
            Box::new(writer),
        ))
    }
}

fn create_named_pipe_server(
    addr: &str,
    owner_sid: &str,
    first_pipe_instance: bool,
) -> eyre::Result<NamedPipeServer> {
    let mut security_attributes =
        crate::machine::security::named_pipe_security_attributes(owner_sid)?;
    let mut options = ServerOptions::new();
    if first_pipe_instance {
        options.first_pipe_instance(true);
    }
    // SAFETY: the security attributes are built from a live, valid security descriptor and
    // remain alive for the duration of the creation call.
    Ok(unsafe {
        options.create_with_security_attributes_raw(addr, security_attributes.as_mut_ptr())?
    })
}

fn collect_published_drive_summaries_for_letters(
    sync_dir: &std::path::Path,
    drive_letters: &[DriveLetter],
) -> eyre::Result<Vec<crate::machine::status::PublishedDriveSummary>> {
    drive_letters
        .iter()
        .copied()
        .map(|drive_letter| {
            crate::machine::status::collect_published_drive_summaries(
                sync_dir,
                &crate::windows_utils::storage::DriveLetterPattern(drive_letter.to_string()),
            )
        })
        .collect::<eyre::Result<Vec<_>>>()
        .map(|summaries| summaries.into_iter().flatten().collect())
}

/// # Errors
///
/// Returns an error if the daemon runtime cannot be started.
pub fn run_daemon(
    service_mode: bool,
    console_pid: Option<u32>,
    cancellation_scope: CancellationScope,
) -> eyre::Result<()> {
    if service_mode {
        run_windows_service_dispatcher(cancellation_scope)
    } else {
        let config = MachineConfig::load()?;
        run_daemon_runtime(config, console_pid, cancellation_scope)
    }
}

fn run_windows_service_dispatcher(cancellation_scope: CancellationScope) -> eyre::Result<()> {
    *SERVICE_CANCELLATION_TOKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancellation_scope);
    let config = MachineConfig::load()?;
    let mut service_name = crate::machine::security::encode_wide(&config.service_name);
    let mut table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: windows::core::PWSTR(service_name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];

    // SAFETY: The service dispatch table is valid for this call and includes the required trailing null entry.
    unsafe { StartServiceCtrlDispatcherW(table.as_mut_ptr()) }?;
    Ok(())
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows::core::PWSTR) {
    if let Err(error) = service_main_impl() {
        tracing::error!(error = ?error, "teamy-mft daemon service failed");
    }
}

fn service_main_impl() -> eyre::Result<()> {
    let config = MachineConfig::load()?;
    let service_name = config.service_name.as_str().easy_pcwstr()?;
    // SAFETY: The service name pointer remains valid for the call and the handler function has the required ABI.
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(service_name.as_ref(), Some(service_control_handler), None)
    }?;
    SERVICE_STATUS_HANDLE_SLOT.store(handle.0 as isize, Ordering::Relaxed);
    set_service_status(handle, SERVICE_START_PENDING)?;
    set_service_status(handle, SERVICE_RUNNING)?;
    let cancellation_token = SERVICE_CANCELLATION_TOKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .ok_or_else(|| eyre::eyre!("service cancellation token was not initialized"))?;
    // SCM starts the service elevated, without an interactive console to preserve.
    let run_result = run_daemon_runtime(config, None, cancellation_token);
    let _ = set_service_status(handle, SERVICE_STOPPED);
    SERVICE_STATUS_HANDLE_SLOT.store(0, Ordering::Relaxed);
    *SERVICE_CANCELLATION_TOKEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    run_result
}

unsafe extern "system" fn service_control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(cancellation_token) = SERVICE_CANCELLATION_TOKEN
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                cancellation_token.request_cancel("Windows service stop requested");
            }
            if let Some(handle) = current_service_status_handle() {
                let _ = set_service_status(handle, SERVICE_STOP_PENDING);
            }
            NO_ERROR.0
        }
        _ => NO_ERROR.0,
    }
}

fn current_service_status_handle() -> Option<SERVICE_STATUS_HANDLE> {
    let raw = SERVICE_STATUS_HANDLE_SLOT.load(Ordering::Relaxed);
    (raw != 0).then_some(SERVICE_STATUS_HANDLE(raw as *mut c_void))
}

fn set_service_status(
    handle: SERVICE_STATUS_HANDLE,
    current_state: SERVICE_STATUS_CURRENT_STATE,
) -> eyre::Result<()> {
    let controls = if current_state == SERVICE_START_PENDING {
        0
    } else {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: current_state,
        dwControlsAccepted: controls,
        dwWin32ExitCode: NO_ERROR.0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: `handle` comes from the SCM and `status` is fully initialized for the duration of the call.
    unsafe { SetServiceStatus(handle, &raw const status) }?;
    Ok(())
}

fn run_daemon_runtime(
    config: MachineConfig,
    console_pid: Option<u32>,
    cancellation_scope: CancellationScope,
) -> eyre::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    runtime.block_on(local.run_until(async move {
        info!(
            service_name = %config.service_name,
            sync_dir = %config.sync_dir.display(),
            pipe_name = %config.pipe_name,
            "Daemon runtime starting"
        );
        debug!("Checking machine cache protection before binding daemon pipe");
        let protection_status =
            crate::machine::security::query_path_protection_status(&config.sync_dir, &config.owner_sid)?;
        crate::machine::security::warn_if_path_protection_disabled(
            &config.sync_dir,
            &protection_status,
        );
        debug!("Machine cache protection check completed");
        let service =
            MachineDaemonService::new(config.clone(), console_pid, cancellation_scope.clone());
        let last_activity = Arc::new(StdMutex::new(Instant::now()));
        let active_connections = Arc::new(AtomicUsize::new(0));
        let idle_timeout = Duration::from_secs(config.idle_timeout_secs);
        debug!("Binding daemon named pipe");
        let acceptor =
            MachineDaemonPipeAcceptor::bind(config.pipe_name.clone(), config.owner_sid.clone())?;
        info!(
            service_name = %config.service_name,
            pipe_name = %config.pipe_name,
            idle_timeout_secs = config.idle_timeout_secs,
            "Daemon named pipe bound and ready"
        );
        let installed_exe = config.installed_service_exe_path.as_ref().map_or_else(
            crate::machine::config::installed_service_exe_path,
            |path| path.as_path().to_path_buf(),
        );
        crate::machine::update::apply_signed_update::cleanup_previous_service_binary(&installed_exe);

        loop {
            if cancellation_scope.is_cancelled() {
                break;
            }
            if active_connections.load(Ordering::Relaxed) == 0
                && last_daemon_activity_elapsed(&last_activity) >= idle_timeout
            {
                break;
            }

            tokio::select! {
                accept_result = acceptor.accept() => {
                    let link = accept_result?;
                    let rpc_service = service.clone();
                    mark_daemon_activity(&last_activity);
                    active_connections.fetch_add(1, Ordering::Relaxed);
                    let active_connections = Arc::clone(&active_connections);
                    let last_activity = Arc::clone(&last_activity);
                    tokio::task::spawn_local(async move {
                        let response = vox::acceptor_on(link)
                            .on_lane(crate::machine::ipc::MachineDaemonRpcDispatcher::new(rpc_service))
                            .establish_connection()
                            .await;
                        match response {
                            Ok(connection) => {
                                tracing::debug!("Daemon RPC connection established");
                                connection.closed().await;
                                tracing::debug!("Daemon RPC connection closed");
                            }
                            Err(error) => {
                                tracing::warn!(error = %error, "Daemon RPC connection failed");
                            }
                        }
                        mark_daemon_activity(&last_activity);
                        active_connections.fetch_sub(1, Ordering::Relaxed);
                    });
                }
                () = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }

        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while active_connections.load(Ordering::Relaxed) > 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        service.worker.flush();
        service.worker.stop();
        Ok(())
    }))
}

fn mark_daemon_activity(last_activity: &StdMutex<Instant>) {
    if let Ok(mut last_activity) = last_activity.lock() {
        *last_activity = Instant::now();
    }
}

fn last_daemon_activity_elapsed(last_activity: &StdMutex<Instant>) -> Duration {
    last_activity
        .lock()
        .map_or(Duration::ZERO, |last_activity| last_activity.elapsed())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "catch_unwind returns owned boxed panic payloads"
)]
fn machine_error_from_panic(
    context: &'static str,
    payload: Box<dyn std::any::Any + Send>,
) -> MachineError {
    let detail = if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        String::from("non-string panic payload")
    };
    warn!(context, detail, "Daemon request panicked");
    MachineError::degraded(format!("{context}: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::DaemonRuntimeState;
    use super::DaemonWorker;
    use super::DaemonWorkerCommand;
    use super::DaemonWorkerStatusSnapshot;
    use super::DriveWorker;
    use super::DriveWorkerCommand;
    use super::DriveWorkerRuntimeMode;
    use super::DriveWorkerState;
    use super::DriveWorkerStatusSnapshot;
    use super::MachineDaemonService;
    use super::collect_warm_drive_letters;
    use super::run_drive_worker;
    use super::warm_next_drive_worker;
    use crate::cancellation::CancellationToken;
    use crate::cli::RecoveryCommand;
    use crate::domain::DriveLetter;
    use crate::machine::DriveArtifactInfo;
    use crate::machine::MachineConfig;
    use crate::machine::ipc::MachineDaemonRpcClient;
    use crate::machine::ipc::MachineDaemonRpcDispatcher;
    use crate::machine::ipc::MachineErrorKind;
    use crate::machine::ipc::sync_with_client;
    use crate::query::QueryPlan;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use crate::sync::SyncPlan;
    use crate::windows_utils::storage::DriveLetterPattern;
    use rustc_hash::FxHashMap;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;
    use std::time::Instant;
    use uom::si::information::byte;
    use uom::si::usize::Information;

    fn state(
        temp_dir: &tempfile::TempDir,
        drive: DriveLetter,
        mode: DriveWorkerRuntimeMode,
    ) -> DriveWorkerState {
        DriveWorkerState {
            drive,
            sync_dir: temp_dir.path().to_path_buf(),
            mode,
            state: None,
            snapshot_only: None,
            degraded: None,
            loading: false,
            active_jobs: 0,
        }
    }

    fn wait_for_drive_worker_snapshot(
        worker: &DriveWorker,
        mut ready: impl FnMut(&DriveWorkerStatusSnapshot) -> bool,
    ) -> DriveWorkerStatusSnapshot {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = worker.snapshot();
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "drive worker snapshot did not reach expected state: {snapshot:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn cancelled_drive_query_does_not_mark_drive_snapshot_only() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let cancel = scope.clone();
            cancel.request_cancel("test cancellation");
            let mut state = state(
                &temp_dir,
                DriveLetter::Z,
                DriveWorkerRuntimeMode::LiveObserved,
            );

            let result = state.query_with_cancel(&QueryPlan::new("music"), &cancel)?;

            assert_eq!(result.rows, Vec::new());
            assert!(result.degraded.is_none());
            assert!(state.snapshot_only.is_none());
            assert!(state.degraded.is_none());
            Ok(())
        })
    }

    #[test]
    fn cancelled_live_refresh_leaves_drive_available_for_retry() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let config = MachineConfig::new(
                crate::machine::security::current_user_sid_string()?,
                Some(temp_dir.path().to_path_buf()),
            );
            let mut state = DaemonRuntimeState::new(&config, None);
            scope.request_cancel("cancelled before replay");

            let error = state.refresh_drive(DriveLetter::D, &scope).unwrap_err();

            assert_eq!(error.kind, MachineErrorKind::Cancelled);
            assert!(state.loading.is_empty());
            assert!(state.degraded.is_empty());
            Ok(())
        })
    }

    #[tokio::test]
    async fn daemon_sync_cancellation_waits_for_worker_and_allows_next_request() -> eyre::Result<()>
    {
        CancellationToken::new().with_async_scope(|scope| async move {
            let temp_dir = tempfile::tempdir()?;
            let sync_dir = temp_dir.path().to_path_buf();
            let config = MachineConfig::new(String::new(), Some(sync_dir.clone()));
            let (tx, rx) = crossbeam_channel::unbounded();
            let service = MachineDaemonService {
                config,
                worker: DaemonWorker {
                    tx,
                    status: Arc::new(StdMutex::new(DaemonWorkerStatusSnapshot::default())),
                    drive_workers: Arc::new(StdMutex::new(FxHashMap::default())),
                    sync_dir,
                    cancellation_token: CancellationToken::new(),
                    cancellation_scope: scope.clone(),
                },
                cancellation_scope: scope.clone(),
                update_lock: Arc::new(tokio::sync::Mutex::new(())),
            };
            let (client_link, server_link) = vox::memory_link_pair(16);
            let server = tokio::spawn(async move {
                vox::acceptor_on(server_link)
                    .on_lane(MachineDaemonRpcDispatcher::new(service))
                    .establish_connection()
                    .await
            });
            let client = vox::initiator_on(client_link)
                .establish::<MachineDaemonRpcClient>()
                .await?;
            let _connection = server.await??;
            let plan = SyncPlan {
                drive_letter_pattern: "D".parse()?,
                ..SyncPlan::default()
            };
            let (progress, _progress_rx) = vox::channel();
            let (logs, _logs_rx) = vox::channel();
            let first_client = client.clone();
            let first_plan = plan.clone();
            let (client_signal, sync) = scope.with_async_child_scope(|client_cancel| async move {
                eyre::Ok(
                    sync_with_client(first_client, first_plan, progress, logs, &client_cancel)
                        .await,
                )
            });
            let sync = tokio::spawn(sync);
            let first_rx = rx.clone();
            let budget = Duration::from_secs(5);
            let DaemonWorkerCommand::Sync { cancel, response, .. } =
                tokio::task::spawn_blocking(move || first_rx.recv_timeout(budget)).await??
            else {
                panic!("expected drive sync");
            };

            client_signal.request_cancel("Ctrl+C");
            tokio::time::timeout(budget, cancel.cancelled()).await?;
            assert!(!sync.is_finished(), "client must wait for the worker response");
            assert!(!scope.is_cancelled(), "service scope must remain usable");
            response
                .send(Err(cancel.bail_if_cancelled().unwrap_err().into()))
                .unwrap();
            let error = tokio::time::timeout(budget, sync).await???.unwrap_err();
            assert!(
                matches!(error, vox::VoxError::User(error) if error.kind == MachineErrorKind::Cancelled)
            );

            let (progress, _followup_progress_rx) = vox::channel();
            let (logs, _followup_logs_rx) = vox::channel();
            let finish = tokio::task::spawn_blocking(move || {
                let DaemonWorkerCommand::Sync { cancel, response, .. } = rx.recv_timeout(budget)?
                else {
                    panic!("expected a second drive sync");
                };
                cancel.bail_if_cancelled()?;
                response.send(Ok(())).unwrap();
                eyre::Ok(())
            });
            tokio::time::timeout(
                budget,
                sync_with_client(client, plan, progress, logs, &scope),
            )
            .await??;
            finish.await??;
            Ok(())
        }).await
    }

    #[test]
    fn drive_query_load_failure_without_cancel_reports_degraded() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let cancel = scope.clone();
            let mut state = state(
                &temp_dir,
                DriveLetter::Z,
                DriveWorkerRuntimeMode::LiveObserved,
            );

            let error = state
                .query_with_cancel(&QueryPlan::new("music"), &cancel)
                .expect_err("missing published files should degrade when not cancelled");

            assert!(error.message.contains(
                &RecoveryCommand::RebuildSearchIndex(DriveLetterPattern("Z".into())).render()?
            ));
            assert!(!cancel.is_cancelled());
            Ok(())
        })
    }

    #[test]
    fn published_index_only_mode_queries_base_index_without_live_state() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: String::from(r"C:\music\track.flac").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?
            .write_to_path(&paths.base_index_path)?;

            let cancel = scope.clone();
            let mut state = state(
                &temp_dir,
                DriveLetter::C,
                DriveWorkerRuntimeMode::PublishedIndexOnly,
            );

            let result = state.query_with_cancel(&QueryPlan::new("track"), &cancel)?;

            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].path.as_str(), r"C:\music\track.flac");
            assert!(result.degraded.is_none());
            assert!(state.state.is_none());
            assert!(state.snapshot_only.is_none());
            assert!(state.degraded.is_none());
            Ok(())
        })
    }

    #[test]
    fn snapshot_only_query_uses_published_index_without_retrying_live_load() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: String::from(r"C:\cache\CACHEDIR.TAG").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?
            .write_to_path(&paths.base_index_path)?;
            let mut state = state(
                &temp_dir,
                DriveLetter::C,
                DriveWorkerRuntimeMode::LiveObserved,
            );
            let reason = String::from("USN journal unavailable; using published snapshot");
            state.mark_snapshot_only(reason.clone());

            let result = state.query_with_cancel(&QueryPlan::new("<CACHEDIR.TAG>"), &scope)?;

            assert_eq!(result.rows.len(), 1);
            assert_eq!(result.rows[0].path.as_str(), r"C:\cache\CACHEDIR.TAG");
            assert_eq!(result.degraded, Some((DriveLetter::C, reason.clone())));
            assert_eq!(state.snapshot_only.as_deref(), Some(reason.as_str()));
            assert!(state.state.is_none());
            assert!(state.degraded.is_none());
            assert!(!state.loading);
            Ok(())
        })
    }

    #[test]
    fn snapshot_only_worker_ignores_queued_warm_requests() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let mut state = state(
                &temp_dir,
                DriveLetter::C,
                DriveWorkerRuntimeMode::LiveObserved,
            );
            let reason = String::from("USN journal unavailable; using published snapshot");
            state.mark_snapshot_only(reason.clone());
            let (tx, rx) = crossbeam_channel::unbounded();
            tx.send(DriveWorkerCommand::Warm)?;
            tx.send(DriveWorkerCommand::Stop)?;
            let status = StdMutex::new(DriveWorkerStatusSnapshot::default());

            run_drive_worker(&mut state, &rx, &status, &scope);

            assert_eq!(state.snapshot_only.as_deref(), Some(reason.as_str()));
            assert!(state.degraded.is_none());
            assert!(state.state.is_none());
            assert!(!state.loading);
            let snapshot = status.lock().expect("status mutex should not be poisoned");
            assert_eq!(snapshot.snapshot_only.as_deref(), Some(reason.as_str()));
            assert!(snapshot.degraded.is_none());
            Ok(())
        })
    }

    #[test]
    fn warm_scheduler_skips_snapshot_only_drive_workers() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let mut state = DaemonRuntimeState {
                owner_sid: String::new(),
                sync_dir: temp_dir.path().to_path_buf(),
                console_pid: None,
                drives: FxHashMap::default(),
                degraded: FxHashMap::default(),
                loading: FxHashMap::default(),
                active_jobs: 0,
                warm_drive_letters: vec![DriveLetter::C],
                next_warm_drive_index: 0,
                warm_not_before: Instant::now(),
            };
            let (tx, rx) = crossbeam_channel::unbounded();
            let worker = DriveWorker {
                drive: DriveLetter::C,
                tx,
                status: Arc::new(StdMutex::new(DriveWorkerStatusSnapshot {
                    snapshot_only: Some(String::from("USN journal unavailable")),
                    ..DriveWorkerStatusSnapshot::default()
                })),
                cancellation_token: CancellationToken::new(),
            };
            let workers = StdMutex::new(FxHashMap::from_iter([(DriveLetter::C, worker)]));

            warm_next_drive_worker(&mut state, &workers, &scope);

            match rx.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(error) => panic!("snapshot-only worker channel failed: {error}"),
                Ok(_) => panic!("snapshot-only workers must not be warmed again"),
            }
            Ok(())
        })
    }

    #[test]
    fn published_index_only_worker_ignores_warm_requests() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let worker = DriveWorker::start(
                DriveLetter::C,
                temp_dir.path().to_path_buf(),
                DriveWorkerRuntimeMode::PublishedIndexOnly,
                &scope,
            );

            worker.warm();
            let snapshot = wait_for_drive_worker_snapshot(&worker, |snapshot| !snapshot.loading);
            worker.stop();
            scope.bail_if_cancelled()?;

            assert!(!snapshot.loaded);
            assert!(!snapshot.loading);
            assert!(snapshot.snapshot_only.is_none());
            assert!(snapshot.degraded.is_none());
            assert_eq!(snapshot.active_jobs, 0);
            Ok(())
        })
    }

    #[test]
    fn warm_next_drive_worker_uses_published_index_without_raw_mft() -> eyre::Result<()> {
        CancellationToken::new().with_scope(|scope| {
            let temp_dir = tempfile::tempdir()?;
            let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
            std::fs::create_dir_all(
                paths
                    .base_index_path
                    .parent()
                    .expect("published index path should have a parent"),
            )?;
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: String::from(r"C:\music\track.flac").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?
            .write_to_path(&paths.base_index_path)?;
            assert!(!paths.mft_path.exists());

            let warm_drive_letters = collect_warm_drive_letters(temp_dir.path());
            assert_eq!(warm_drive_letters, vec![DriveLetter::C]);

            let mut state = DaemonRuntimeState {
                owner_sid: String::new(),
                sync_dir: temp_dir.path().to_path_buf(),
                console_pid: None,
                drives: FxHashMap::default(),
                degraded: FxHashMap::default(),
                loading: FxHashMap::default(),
                active_jobs: 0,
                warm_drive_letters,
                next_warm_drive_index: 0,
                warm_not_before: Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .expect("instant subtraction within one second should succeed"),
            };
            let drive_workers = StdMutex::new(FxHashMap::default());

            let cancellation_token = scope.clone();
            warm_next_drive_worker(&mut state, &drive_workers, &cancellation_token);

            let worker = drive_workers
                .lock()
                .expect("drive worker registry poisoned")
                .get(&DriveLetter::C)
                .expect("warmup should create a drive worker")
                .clone();
            let snapshot = wait_for_drive_worker_snapshot(&worker, |snapshot| {
                snapshot.snapshot_only.is_some()
            });
            worker.stop();

            assert!(!snapshot.loaded);
            assert!(!snapshot.loading);
            assert!(snapshot.snapshot_only.is_some());
            assert!(snapshot.degraded.is_none());
            Ok(())
        })
    }

    #[tokio::test]
    async fn daemon_query_batch_streams_bracketed_token_hits_over_vox() -> eyre::Result<()> {
        CancellationToken::new()
            .with_async_scope(|scope| async move {
                let temp_dir = tempfile::tempdir()?;
                let sync_dir = temp_dir.path().to_path_buf();
                let paths = DriveArtifactInfo::new(&sync_dir, DriveLetter::C);
                SearchIndexBytesMut::from_rows(
                    SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(256), 2),
                    &[
                        SearchIndexPathRow {
                            path: String::from(r"C:\Archive\Clip [yt_dQw4w9WgXcQ].mkv").into(),
                            has_deleted_entries: false,
                            frn: Some((1_u64 << 48) | 0x0065),
                            modified_unix_ms: Some(1_735_000_000_000),
                            size_bytes: Some(4096),
                        },
                        SearchIndexPathRow {
                            path: String::from(r"C:\Archive\Post [x_1893204912345678901].json")
                                .into(),
                            has_deleted_entries: false,
                            frn: Some((1_u64 << 48) | 0x0066),
                            modified_unix_ms: Some(1_735_000_001_000),
                            size_bytes: Some(512),
                        },
                    ],
                )?
                .write_to_path(&paths.base_index_path)?;

                let config = MachineConfig::new(String::new(), Some(sync_dir.clone()));
                let (tx, _rx) = crossbeam_channel::unbounded();
                let drive_worker = DriveWorker::start(
                    DriveLetter::C,
                    sync_dir.clone(),
                    DriveWorkerRuntimeMode::PublishedIndexOnly,
                    &scope,
                );
                let mut drive_workers = FxHashMap::default();
                drive_workers.insert(DriveLetter::C, drive_worker.clone());

                let service = MachineDaemonService {
                    config,
                    worker: DaemonWorker {
                        tx,
                        status: Arc::new(StdMutex::new(DaemonWorkerStatusSnapshot::default())),
                        drive_workers: Arc::new(StdMutex::new(drive_workers)),
                        sync_dir,
                        cancellation_token: CancellationToken::new(),
                        cancellation_scope: scope.clone(),
                    },
                    cancellation_scope: scope.clone(),
                    update_lock: Arc::new(tokio::sync::Mutex::new(())),
                };
                let (client_link, server_link) = vox::memory_link_pair(16);
                let server = tokio::spawn(async move {
                    vox::acceptor_on(server_link)
                        .on_lane(MachineDaemonRpcDispatcher::new(service))
                        .establish_connection()
                        .await
                });
                let client = vox::initiator_on(client_link)
                    .establish::<MachineDaemonRpcClient>()
                    .await?;
                let _connection = server.await??;

                let (hits_tx, mut hits_rx) = vox::channel::<crate::query::BatchLookupHit>();
                let (logs_tx, _logs_rx) = vox::channel();
                let (_cancel_tx, cancel_rx) = vox::channel::<u8>();

                let request = crate::query::BatchLookupRequest {
                    needles: vec![
                        String::from("dQw4w9WgXcQ"),
                        String::from("missing_id"),
                        String::from("x_1893204912345678901"),
                    ],
                    mode: crate::query::BatchLookupMode::BracketedToken,
                    case_sensitive: true,
                    drive_letter_pattern: DriveLetterPattern(String::from("C")),
                    ..Default::default()
                };

                let rpc = tokio::spawn(async move {
                    client
                        .query_batch(request, hits_tx, logs_tx, cancel_rx)
                        .await
                });
                let mut received = Vec::new();
                while let Some(hit) = hits_rx.recv().await? {
                    received.push(hit.get().clone());
                }
                let _correlation_id = rpc.await??;
                drive_worker.stop();

                assert_eq!(received.len(), 2);
                assert_eq!(received[0].needle_index, 0);
                assert_eq!(
                    received[0].path.as_str(),
                    r"C:\Archive\Clip [yt_dQw4w9WgXcQ].mkv"
                );
                assert_eq!(received[1].needle_index, 2);
                assert_eq!(
                    received[1].path.as_str(),
                    r"C:\Archive\Post [x_1893204912345678901].json"
                );
                Ok(())
            })
            .await
    }

    #[tokio::test]
    async fn daemon_apply_signed_update_fails_closed_without_policy_over_vox() -> eyre::Result<()> {
        CancellationToken::new()
            .with_async_scope(|scope| async move {
                let temp_dir = tempfile::tempdir()?;
                let sync_dir = temp_dir.path().to_path_buf();
                let config = MachineConfig::new(String::new(), Some(sync_dir.clone()));
                let (tx, _rx) = crossbeam_channel::unbounded();
                let service = MachineDaemonService {
                    config,
                    worker: DaemonWorker {
                        tx,
                        status: Arc::new(StdMutex::new(DaemonWorkerStatusSnapshot::default())),
                        drive_workers: Arc::new(StdMutex::new(FxHashMap::default())),
                        sync_dir,
                        cancellation_token: CancellationToken::new(),
                        cancellation_scope: scope.clone(),
                    },
                    cancellation_scope: scope.clone(),
                    update_lock: Arc::new(tokio::sync::Mutex::new(())),
                };
                let (client_link, server_link) = vox::memory_link_pair(16);
                let server = tokio::spawn(async move {
                    vox::acceptor_on(server_link)
                        .on_lane(MachineDaemonRpcDispatcher::new(service))
                        .establish_connection()
                        .await
                });
                let client = vox::initiator_on(client_link)
                    .establish::<MachineDaemonRpcClient>()
                    .await?;
                let _connection = server.await??;

                let (logs_tx, _logs_rx) = vox::channel();
                let request = crate::machine::ipc::ApplySignedUpdateRequest {
                    candidate_exe_path: temp_dir.path().join("candidate.exe").display().to_string(),
                    manifest: crate::machine::update::SignedUpdateManifest {
                        schema_version: 1,
                        target_service: String::from("teamy-mft-daemon"),
                        app_version: String::from("0.7.2"),
                        git_revision: String::from("abcdef1"),
                        build_unix_ms: 9_999_999_999_999,
                        update_sequence: 1,
                        exe_sha256: "a".repeat(64),
                    },
                    phone_cosignature_b64: None,
                };
                let error = client
                    .apply_signed_update(request, logs_tx)
                    .await
                    .expect_err("apply_signed_update without policy must fail closed");
                assert!(
                    matches!(error, vox::VoxError::User(ref user_err) if user_err.kind == MachineErrorKind::RequestInvalid && user_err.message.contains("Signed self-updates are disabled")),
                    "unexpected error: {error:?}"
                );
                assert!(
                    !scope.is_cancelled(),
                    "rejected signed update must not shut down the daemon"
                );
                Ok(())
            })
            .await
    }
}
