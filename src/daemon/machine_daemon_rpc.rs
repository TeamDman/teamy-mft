use crate::daemon::ApplySignedUpdateRequest;
use crate::daemon::ApplySignedUpdateResponse;
use crate::daemon::CorrelationId;
use crate::daemon::DaemonLogWireEvent;
use crate::daemon::LogStreamRequest;
use crate::daemon::MachineError;
use crate::daemon::PingResponse;
use crate::daemon::QueryResponse;
use crate::daemon::StatusRequest;
use crate::daemon::StatusResponse;
use crate::daemon::UsnJournalRequest;
use crate::daemon::UsnJournalStatus;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupRequest;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::sync::SyncPlan;
use crate::sync::SyncProgressEvent;

#[vox::service]
pub trait MachineDaemonRpc {
    async fn ping(&self, logs: vox::Tx<DaemonLogWireEvent>) -> Result<PingResponse, MachineError>;

    async fn shutdown(&self, logs: vox::Tx<DaemonLogWireEvent>) -> Result<(), MachineError>;

    async fn query(
        &self,
        query_plan: QueryPlan,
        logs: vox::Tx<DaemonLogWireEvent>,
    ) -> Result<QueryResponse, MachineError>;

    async fn query_stream(
        &self,
        query_plan: QueryPlan,
        rows: vox::Tx<QueryResultRow>,
        logs: vox::Tx<DaemonLogWireEvent>,
        cancel: vox::Rx<u8>,
    ) -> Result<CorrelationId, MachineError>;

    async fn query_batch(
        &self,
        request: BatchLookupRequest,
        hits: vox::Tx<BatchLookupHit>,
        logs: vox::Tx<DaemonLogWireEvent>,
        cancel: vox::Rx<u8>,
    ) -> Result<CorrelationId, MachineError>;

    async fn sync(
        &self,
        sync_plan: SyncPlan,
        progress: vox::Tx<SyncProgressEvent>,
        logs: vox::Tx<DaemonLogWireEvent>,
        cancel: vox::Rx<u8>,
    ) -> Result<(), MachineError>;

    async fn status(
        &self,
        status_request: StatusRequest,
        logs: vox::Tx<DaemonLogWireEvent>,
    ) -> Result<StatusResponse, MachineError>;

    async fn query_usn_journal(
        &self,
        usn_journal_request: UsnJournalRequest,
        logs: vox::Tx<DaemonLogWireEvent>,
    ) -> Result<UsnJournalStatus, MachineError>;

    async fn stream_logs(
        &self,
        log_stream_request: LogStreamRequest,
        logs: vox::Tx<DaemonLogWireEvent>,
        cancel: vox::Rx<u8>,
    ) -> Result<(), MachineError>;

    async fn apply_signed_update(
        &self,
        request: ApplySignedUpdateRequest,
        logs: vox::Tx<DaemonLogWireEvent>,
    ) -> Result<ApplySignedUpdateResponse, MachineError>;
}
