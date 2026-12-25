use crate::machine::MachineConfig;
use crate::machine::ipc::CorrelationId;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupRequest;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QuerySession;
use eyre::WrapErr;
use std::fmt;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;
use teamy_cancellation::CancellationErrorExt;
use teamy_cancellation::CancellationScope;
use tracing::debug;
use tracing::info_span;

pub type QueryRowVisitor<'a> = dyn FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>> + 'a;
pub type BatchLookupHitVisitor<'a> =
    dyn FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<(), ()>> + 'a;

/// A lightweight backend selector for one-shot queries.
///
/// Use `QueryRuntime` when the caller wants a single query against either the
/// daemon RPC backend or the in-process local backend without holding
/// onto a persistent session. For repeated in-process queries, prefer
/// `QuerySession`.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum QueryRuntime {
    Local,
    DaemonRpc,
}

struct LocalQueryVisitor {
    cancel: CancellationScope,
    query_session: QuerySession,
    query_plan: QueryPlan,
}

struct DaemonQueryVisitor {
    cancel: CancellationScope,
    rows_rx: vox::Rx<QueryResultRow>,
    cleanup: DaemonQueryCleanup,
}

struct LocalBatchLookupVisitor {
    cancel: CancellationScope,
    query_session: QuerySession,
    request: BatchLookupRequest,
}

struct DaemonBatchLookupVisitor {
    cancel: CancellationScope,
    hits_rx: vox::Rx<BatchLookupHit>,
    cleanup: DaemonQueryCleanup,
}

struct DaemonQueryCleanup {
    response_join: JoinHandle<eyre::Result<CorrelationId>>,
    log_drain: crate::machine::daemon_log::DaemonLogDrain,
    cancel_tx: Arc<Mutex<Option<vox::Tx<u8>>>>,
    cancel_watch_stop: mpsc::Sender<()>,
    cancel_watch_join: JoinHandle<eyre::Result<()>>,
}

impl fmt::Debug for DaemonQueryCleanup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonQueryCleanup").finish_non_exhaustive()
    }
}

impl QueryRuntime {
    #[must_use]
    pub const fn published_index_only() -> Self {
        Self::Local
    }

    #[must_use]
    pub const fn daemon_rpc() -> Self {
        Self::DaemonRpc
    }

    /// # Errors
    ///
    /// Returns an error if the configured backend fails while visiting rows.
    pub fn visit_rows(
        self,
        query_plan: QueryPlan,
        cancellation_scope: &CancellationScope,
        mut visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
    ) -> eyre::Result<()> {
        self.visit_rows_dyn(query_plan, cancellation_scope, &mut visit)
    }

    pub(crate) fn visit_rows_dyn(
        self,
        query_plan: QueryPlan,
        cancellation_scope: &CancellationScope,
        visit: &mut QueryRowVisitor<'_>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_rows_dyn").entered();
        match self {
            Self::Local => {
                LocalQueryVisitor::prepare(query_plan, cancellation_scope)?.visit_rows(visit)
            }
            Self::DaemonRpc => {
                DaemonQueryVisitor::prepare(query_plan, cancellation_scope)?.visit_rows(visit)
            }
        }
    }

    /// Resolve a multi-needle [`BatchLookupRequest`] using this runtime backend.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured backend fails while visiting hits.
    pub fn visit_batch_hits(
        self,
        request: BatchLookupRequest,
        cancellation_scope: &CancellationScope,
        mut visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<(), ()>>,
    ) -> eyre::Result<()> {
        self.visit_batch_hits_dyn(request, cancellation_scope, &mut visit)
    }

    pub(crate) fn visit_batch_hits_dyn(
        self,
        request: BatchLookupRequest,
        cancellation_scope: &CancellationScope,
        visit: &mut BatchLookupHitVisitor<'_>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_batch_hits_dyn", needles = request.needles.len()).entered();
        match self {
            Self::Local => {
                LocalBatchLookupVisitor::prepare(request, cancellation_scope)?.visit_hits(visit)
            }
            Self::DaemonRpc => {
                DaemonBatchLookupVisitor::prepare(request, cancellation_scope)?.visit_hits(visit)
            }
        }
    }

    fn visit_daemon_rows_from_channel(
        mut rows_rx: vox::Rx<QueryResultRow>,
        cancellation_scope: &CancellationScope,
        visit: &mut QueryRowVisitor<'_>,
    ) -> eyre::Result<ControlFlow<(), ()>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            while let Some(row) = cancellation_scope
                .cancellable_scope(|_scope| async {
                    match rows_rx.recv().await {
                        Ok(Some(row)) => Ok(Some(row.get().clone())),
                        Ok(None) => Ok(None),
                        Err(error) => {
                            Err(eyre::eyre!("Failed receiving streamed query row: {error}"))
                        }
                    }
                })
                .await?
            {
                cancellation_scope.bail_if_cancelled()?;
                if visit(row)? == ControlFlow::Break(()) {
                    return eyre::Ok(ControlFlow::Break(()));
                }
            }
            eyre::Ok(ControlFlow::Continue(()))
        })
    }

    fn visit_daemon_batch_hits_from_channel(
        mut hits_rx: vox::Rx<BatchLookupHit>,
        cancellation_scope: &CancellationScope,
        visit: &mut BatchLookupHitVisitor<'_>,
    ) -> eyre::Result<ControlFlow<(), ()>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            while let Some(hit) = cancellation_scope
                .cancellable_scope(|_scope| async {
                    match hits_rx.recv().await {
                        Ok(Some(hit)) => Ok(Some(hit.get().clone())),
                        Ok(None) => Ok(None),
                        Err(error) => Err(eyre::eyre!(
                            "Failed receiving streamed batch lookup hit: {error}"
                        )),
                    }
                })
                .await?
            {
                cancellation_scope.bail_if_cancelled()?;
                if visit(hit)? == ControlFlow::Break(()) {
                    return eyre::Ok(ControlFlow::Break(()));
                }
            }
            eyre::Ok(ControlFlow::Continue(()))
        })
    }
}

impl LocalQueryVisitor {
    fn prepare(
        query_plan: QueryPlan,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<Self> {
        Ok(Self {
            cancel: cancellation_scope.clone(),
            query_session: QuerySession::local()?,
            query_plan,
        })
    }

    fn visit_rows(mut self, visit: &mut QueryRowVisitor<'_>) -> eyre::Result<()> {
        let _guard = info_span!("visit_local_rows").entered();
        self.query_session
            .visit_rows_dyn(self.query_plan, &self.cancel, visit)
    }
}

impl DaemonQueryVisitor {
    fn prepare(
        query_plan: QueryPlan,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<Self> {
        let request_cancel = cancellation_scope.clone();
        let config = MachineConfig::load_for_client()?;
        crate::machine::ipc::ensure_daemon_ready(&config)?;
        let (rows_tx, rows_rx) = vox::channel::<QueryResultRow>();
        let (logs_tx, logs_rx) = vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
        let (cancel_tx, cancel_rx) = vox::channel::<u8>();
        let cancel_tx = Arc::new(Mutex::new(Some(cancel_tx)));
        let (cancel_watch_stop, cancel_watch_stop_rx) = mpsc::channel::<()>();
        let cancel_watch_join = std::thread::spawn({
            let request_cancel = request_cancel.clone();
            let cancel_tx = Arc::clone(&cancel_tx);
            move || {
                loop {
                    if request_cancel.is_cancelled() {
                        return send_daemon_cancel(&cancel_tx);
                    }
                    match cancel_watch_stop_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            }
        });
        let response_join = std::thread::spawn(move || {
            crate::machine::ipc::query_stream(&config, query_plan, rows_tx, logs_tx, cancel_rx)
                .wrap_err(
                    "Daemon query failed, re-run without `--daemon` to query the published disk cache",
                )
        });
        Ok(Self {
            cancel: request_cancel,
            rows_rx,
            cleanup: DaemonQueryCleanup {
                response_join,
                log_drain: crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx),
                cancel_tx,
                cancel_watch_stop,
                cancel_watch_join,
            },
        })
    }

    fn visit_rows(self, visit: &mut QueryRowVisitor<'_>) -> eyre::Result<()> {
        let _guard = info_span!("visit_daemon_rows").entered();
        let visit_result =
            QueryRuntime::visit_daemon_rows_from_channel(self.rows_rx, &self.cancel, visit);
        let cleanup = self.cleanup;
        if !matches!(visit_result, Ok(ControlFlow::Continue(()))) {
            let _ = send_daemon_cancel(&cleanup.cancel_tx);
        }
        let cleanup_result = cleanup.finish();
        match (visit_result, cleanup_result) {
            (Ok(_), Ok(())) => Ok(()),
            (Err(error), Ok(())) if error.is_cancellation() => Err(error),
            (Err(error), Ok(())) => Err(error.wrap_err("visitor failed")),
            (Ok(_), Err(error)) => Err(error.wrap_err("cleanup failed")),
            (Err(visit_error), Err(cleanup_error)) if visit_error.is_cancellation() => {
                debug!(
                    error = %cleanup_error,
                    "Daemon query cleanup failed after cancellation"
                );
                Err(visit_error)
            }
            (Err(visit_error), Err(cleanup_error)) => Err(visit_error
                .wrap_err("visitor failed")
                .wrap_err(format!("cleanup also failed: {cleanup_error}"))),
        }
    }
}

impl LocalBatchLookupVisitor {
    fn prepare(
        request: BatchLookupRequest,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<Self> {
        Ok(Self {
            cancel: cancellation_scope.clone(),
            query_session: QuerySession::local()?,
            request,
        })
    }

    fn visit_hits(mut self, visit: &mut BatchLookupHitVisitor<'_>) -> eyre::Result<()> {
        let _guard = info_span!("visit_local_batch_hits").entered();
        self.query_session
            .visit_batch_hits_dyn(self.request, &self.cancel, visit)
    }
}

impl DaemonBatchLookupVisitor {
    fn prepare(
        request: BatchLookupRequest,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<Self> {
        let request_cancel = cancellation_scope.clone();
        let config = MachineConfig::load_for_client()?;
        crate::machine::ipc::ensure_daemon_ready(&config)?;
        let (hits_tx, hits_rx) = vox::channel::<BatchLookupHit>();
        let (logs_tx, logs_rx) = vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
        let (cancel_tx, cancel_rx) = vox::channel::<u8>();
        let cancel_tx = Arc::new(Mutex::new(Some(cancel_tx)));
        let (cancel_watch_stop, cancel_watch_stop_rx) = mpsc::channel::<()>();
        let cancel_watch_join = std::thread::spawn({
            let request_cancel = request_cancel.clone();
            let cancel_tx = Arc::clone(&cancel_tx);
            move || {
                loop {
                    if request_cancel.is_cancelled() {
                        return send_daemon_cancel(&cancel_tx);
                    }
                    match cancel_watch_stop_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            }
        });
        let response_join = std::thread::spawn(move || {
            crate::machine::ipc::query_batch_stream(&config, request, hits_tx, logs_tx, cancel_rx)
                .wrap_err(
                    "Daemon batch lookup failed, re-run without `--daemon` to query the published disk cache",
                )
        });
        Ok(Self {
            cancel: request_cancel,
            hits_rx,
            cleanup: DaemonQueryCleanup {
                response_join,
                log_drain: crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx),
                cancel_tx,
                cancel_watch_stop,
                cancel_watch_join,
            },
        })
    }

    fn visit_hits(self, visit: &mut BatchLookupHitVisitor<'_>) -> eyre::Result<()> {
        let _guard = info_span!("visit_daemon_batch_hits").entered();
        let visit_result =
            QueryRuntime::visit_daemon_batch_hits_from_channel(self.hits_rx, &self.cancel, visit);
        let cleanup = self.cleanup;
        if !matches!(visit_result, Ok(ControlFlow::Continue(()))) {
            let _ = send_daemon_cancel(&cleanup.cancel_tx);
        }
        let cleanup_result = cleanup.finish();
        match (visit_result, cleanup_result) {
            (Ok(_), Ok(())) => Ok(()),
            (Err(error), Ok(())) if error.is_cancellation() => Err(error),
            (Err(error), Ok(())) => Err(error.wrap_err("visitor failed")),
            (Ok(_), Err(error)) => Err(error.wrap_err("cleanup failed")),
            (Err(visit_error), Err(cleanup_error)) if visit_error.is_cancellation() => {
                debug!(
                    error = %cleanup_error,
                    "Daemon batch lookup cleanup failed after cancellation"
                );
                Err(visit_error)
            }
            (Err(visit_error), Err(cleanup_error)) => Err(visit_error
                .wrap_err("visitor failed")
                .wrap_err(format!("cleanup also failed: {cleanup_error}"))),
        }
    }
}

impl DaemonQueryCleanup {
    fn finish(self) -> eyre::Result<()> {
        let _ = self.cancel_watch_stop.send(());
        self.cancel_watch_join.join().map_err(|join_error| {
            eyre::eyre!("Daemon cancel watcher thread panicked: {join_error:?}")
        })??;
        let response = self
            .response_join
            .join()
            .map_err(|join_error| eyre::eyre!("Daemon query thread panicked: {join_error:?}"))??;
        let () = self.log_drain.join().map_err(|join_error| {
            eyre::eyre!("Daemon log drain thread panicked: {join_error:?}")
        })?;
        debug!(
            correlation_id = %response,
            "Daemon-only streamed query completed"
        );
        Ok(())
    }
}

fn send_daemon_cancel(cancel_tx: &Arc<Mutex<Option<vox::Tx<u8>>>>) -> eyre::Result<()> {
    let Some(cancel_tx) = cancel_tx
        .lock()
        .map_err(|poison_error| eyre::eyre!("Daemon cancel sender mutex poisoned: {poison_error}"))?
        .take()
    else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let _ = cancel_tx.send(1).await;
        let _ = cancel_tx.close(Vec::new().into()).await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::QueryRuntime;

    #[test]
    fn runtime_constructors_select_expected_backend() {
        assert_eq!(QueryRuntime::published_index_only(), QueryRuntime::Local);
        assert_eq!(QueryRuntime::daemon_rpc(), QueryRuntime::DaemonRpc);
    }
}
