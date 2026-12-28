//! Regression for the published Phon explicit-proxy schema and RPC path.
#![allow(
    dead_code,
    reason = "The actual RPC module is included to exercise its generated schema and dispatch surface"
)]

pub use teamy_mft::daemon;
pub use teamy_mft::query;
pub use teamy_mft::sync;

#[path = "../src/daemon/machine_daemon_rpc.rs"]
mod actual_rpc;

#[cfg(test)]
mod tests {
    use super::*;
    use daemon::*;
    use facet::Facet;
    use query::BatchLookupHit;
    use query::BatchLookupMode;
    use query::BatchLookupRequest;
    use query::QueryFilterRuleLine;
    use query::QueryLimit;
    use query::QueryPlan;
    use query::QueryResultRow;
    use query::RuleDirective;
    use std::time::Duration;
    use teamy_mft::domain::DriveLetter;

    #[test]
    fn actual_query_stream_schema_supports_numeric_proxies() {
        let service = actual_rpc::machine_daemon_rpc_service_descriptor();
        let method = service
            .methods
            .iter()
            .find(|m| m.method_name == "query_stream")
            .unwrap();
        assert_eq!(method.id, vox_types::MethodId(6_665_204_681_412_186_470));
        let plan = vox_types::SchemaSendTracker::plan_for_method_args(method).unwrap();
        let method_payload_len = plan.to_payload().0.len();
        assert!(method_payload_len > 0);
        tracing::info!(
            method_id = ?method.id,
            schema_payload_bytes = method_payload_len,
            "Validated query_stream method schema"
        );
        for (name, shape) in [
            ("QueryPlan", QueryPlan::SHAPE),
            ("QueryFilterRuleLine", QueryFilterRuleLine::SHAPE),
            ("RuleDirective", RuleDirective::SHAPE),
            ("QueryLimit", QueryLimit::SHAPE),
            (
                "FacetSafeNonZeroUsizeOption",
                teamy_mft::domain::FacetSafeNonZeroUsizeOption::SHAPE,
            ),
        ] {
            let plan = vox_types::SchemaSendTracker::plan_for_shape(shape).unwrap();
            let payload_len = plan.to_payload().0.len();
            assert!(payload_len > 0, "{name} schema payload should not be empty");
            tracing::info!(
                name,
                schema_payload_bytes = payload_len,
                "Validated shape schema"
            );
        }
    }

    #[test]
    fn drive_letter_dtos_keep_character_serialization_and_validated_schemas() -> eyre::Result<()> {
        for shape in [
            DriveLetter::SHAPE,
            StatusRequest::SHAPE,
            StatusResponse::SHAPE,
            UsnJournalRequest::SHAPE,
            UsnJournalStatus::SHAPE,
        ] {
            assert_ne!(
                vox_types::SchemaSendTracker::plan_for_shape(shape)?
                    .to_payload()
                    .0,
                Vec::new()
            );
        }

        let request = UsnJournalRequest {
            drive_letter: DriveLetter::C,
        };
        assert_eq!(facet_json::to_string(&request)?, r#"{"drive_letter":"C"}"#);
        assert_eq!(
            facet_json::from_str::<UsnJournalRequest>(r#"{"drive_letter":"c"}"#)?,
            request
        );
        let status: StatusRequest = facet_json::from_str(r#"{"drive_letters":["c","D"]}"#)?;
        assert_eq!(status.drive_letters, [DriveLetter::C, DriveLetter::D]);
        for invalid in ["?", "1", "é", "CC"] {
            let json = format!(r#"{{"drive_letter":"{invalid}"}}"#);
            let _error = facet_json::from_str::<UsnJournalRequest>(&json)
                .expect_err("invalid drive letters must be rejected over JSON");
        }
        Ok(())
    }

    #[derive(Clone, Default)]
    struct Service {
        expected_sync_parallel: usize,
    }

    impl MachineDaemonRpc for Service {
        fn ping(
            &self,
            _: vox::Tx<DaemonLogWireEvent>,
        ) -> impl std::future::Future<Output = Result<PingResponse, MachineError>> {
            std::future::poll_fn(|_| unreachable!())
        }
        fn shutdown(
            &self,
            _: vox::Tx<DaemonLogWireEvent>,
        ) -> impl std::future::Future<Output = Result<(), MachineError>> {
            std::future::poll_fn(|_| unreachable!())
        }
        fn query(
            &self,
            _: QueryPlan,
            _: vox::Tx<DaemonLogWireEvent>,
        ) -> impl std::future::Future<Output = Result<QueryResponse, MachineError>> {
            std::future::poll_fn(|_| unreachable!())
        }
        async fn sync(
            &self,
            sync_plan: sync::SyncPlan,
            progress: vox::Tx<sync::SyncProgressEvent>,
            logs: vox::Tx<DaemonLogWireEvent>,
            _cancel: vox::Rx<u8>,
        ) -> Result<(), MachineError> {
            assert_eq!(usize::from(sync_plan.parallel), self.expected_sync_parallel);
            assert_eq!(sync_plan.drive_letter_pattern.as_ref(), "CD");
            progress
                .send(sync::SyncProgressEvent::DriveProgress {
                    drive_letter: DriveLetter::C,
                    phase: sync::SyncDrivePhase::BuildingSearchIndex,
                    completed: 50,
                    total: 100,
                    unit: String::from("rows"),
                    detail: Some(String::from("indexing rows")),
                })
                .await
                .unwrap();
            progress.close(Vec::new().into()).await.unwrap();
            logs.close(Vec::new().into()).await.unwrap();
            Ok(())
        }
        fn status(
            &self,
            _: StatusRequest,
            _: vox::Tx<DaemonLogWireEvent>,
        ) -> impl std::future::Future<Output = Result<StatusResponse, MachineError>> {
            std::future::poll_fn(|_| unreachable!())
        }
        async fn query_usn_journal(
            &self,
            usn_journal_request: UsnJournalRequest,
            logs: vox::Tx<DaemonLogWireEvent>,
        ) -> Result<UsnJournalStatus, MachineError> {
            assert_eq!(usn_journal_request.drive_letter, DriveLetter::C);
            logs.close(Vec::new().into()).await.unwrap();
            Ok(UsnJournalStatus {
                drive_letter: usn_journal_request.drive_letter,
                active: true,
                journal_id: Some(123),
                first_usn: Some(1),
                next_usn: Some(2),
                lowest_valid_usn: Some(1),
                max_usn: Some(9),
                inactive_reason: None,
            })
        }
        fn stream_logs(
            &self,
            _: LogStreamRequest,
            _: vox::Tx<DaemonLogWireEvent>,
            _: vox::Rx<u8>,
        ) -> impl std::future::Future<Output = Result<(), MachineError>> {
            std::future::poll_fn(|_| unreachable!())
        }

        fn apply_signed_update(
            &self,
            _: ApplySignedUpdateRequest,
            _: vox::Tx<DaemonLogWireEvent>,
        ) -> impl std::future::Future<Output = Result<ApplySignedUpdateResponse, MachineError>>
        {
            std::future::poll_fn(|_| unreachable!())
        }

        async fn query_stream(
            &self,
            query_plan: QueryPlan,
            rows: vox::Tx<QueryResultRow>,
            logs: vox::Tx<DaemonLogWireEvent>,
            mut cancel: vox::Rx<u8>,
        ) -> Result<CorrelationId, MachineError> {
            assert_eq!(query_plan, sample_plan());
            rows.send(sample_row()).await.unwrap();
            rows.close(Vec::new().into()).await.unwrap();
            logs.send(sample_log()).await.unwrap();
            logs.close(Vec::new().into()).await.unwrap();
            assert_eq!(*cancel.recv().await.unwrap().unwrap().get(), 7);
            Ok(correlation_id())
        }

        async fn query_batch(
            &self,
            request: BatchLookupRequest,
            hits: vox::Tx<BatchLookupHit>,
            logs: vox::Tx<DaemonLogWireEvent>,
            _cancel: vox::Rx<u8>,
        ) -> Result<CorrelationId, MachineError> {
            assert_eq!(request.mode, BatchLookupMode::BracketedToken);
            hits.send(BatchLookupHit {
                needle_index: 0,
                path: r"C:\Archive\Video [yt_dQw4w9WgXcQ].mkv".to_owned().into(),
                has_deleted_entries: false,
                frn: Some((2_u64 << 48) | 0x004d),
                size_bytes: Some(12_345),
                modified_unix_ms: Some(1_735_000_000_000),
            })
            .await
            .unwrap();
            hits.close(Vec::new().into()).await.unwrap();
            logs.close(Vec::new().into()).await.unwrap();
            Ok(correlation_id())
        }
    }

    fn sample_plan() -> QueryPlan {
        let mut plan = QueryPlan::new("<CACHEDIR.TAG>");
        plan.limit = 42.into();
        plan.r#in = vec![r"C:\qualified".into()];
        plan.filter_rules = vec![
            QueryFilterRuleLine {
                order: None,
                directive: RuleDirective::DefaultInclude,
            },
            QueryFilterRuleLine {
                order: Some(10),
                directive: RuleDirective::Exclude(r"C:\qualified\CACHEDIR.TAG".into()),
            },
        ];
        plan
    }

    fn sample_row() -> QueryResultRow {
        QueryResultRow {
            path: r"C:\qualified\CACHEDIR.TAG".to_owned().into(),
            has_deleted_entries: false,
            is_filtered: true,
            frn: Some((1_u64 << 48) | 0x002a),
            size_bytes: Some(256),
            modified_unix_ms: Some(1_735_000_000_000),
        }
    }

    fn correlation_id() -> CorrelationId {
        "22222222-2222-2222-2222-222222222222".parse().unwrap()
    }

    fn sample_log() -> DaemonLogWireEvent {
        DaemonLogWireEvent {
            timestamp_unix_ms: 1,
            level: DaemonLogLevel::Info,
            target: "phon_proxy_probe".into(),
            file: None,
            line: None,
            message: "query_stream proxy roundtrip".into(),
            request_id: 0,
            method: "query_stream".into(),
            correlation_id: Some(correlation_id().to_string()),
            spans: vec![],
            fields: vec![],
        }
    }

    #[tokio::test]
    async fn actual_query_stream_roundtrips_plan_rows_logs_cancel_and_return() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (client_link, server_link) = vox::memory_link_pair(16);
            let server = tokio::spawn(async move {
                vox::acceptor_on(server_link)
                    .on_lane(MachineDaemonRpcDispatcher::new(Service::default()))
                    .establish_connection()
                    .await
                    .unwrap()
            });
            let client = vox::initiator_on(client_link)
                .establish::<MachineDaemonRpcClient>()
                .await
                .unwrap();
            let _guard = server.await.unwrap();
            let (rows_tx, mut rows_rx) = vox::channel::<QueryResultRow>();
            let (logs_tx, mut logs_rx) = vox::channel::<DaemonLogWireEvent>();
            let (cancel_tx, cancel_rx) = vox::channel::<u8>();
            let rows = tokio::spawn(async move {
                let row = rows_rx.recv().await.unwrap().unwrap().get().clone();
                assert!(rows_rx.recv().await.unwrap().is_none());
                row
            });
            let logs = tokio::spawn(async move {
                let log = logs_rx.recv().await.unwrap().unwrap().get().clone();
                assert!(logs_rx.recv().await.unwrap().is_none());
                log
            });
            let cancel = tokio::spawn(async move {
                cancel_tx.send(7).await.unwrap();
            });
            let result = client
                .query_stream(sample_plan(), rows_tx, logs_tx, cancel_rx)
                .await
                .unwrap();
            assert_eq!(result, correlation_id());
            assert_eq!(rows.await.unwrap(), sample_row());
            assert_eq!(logs.await.unwrap(), sample_log());
            cancel.await.unwrap();
        })
        .await
        .expect("query_stream should complete without daemon/index access");
    }
    #[tokio::test]
    async fn actual_sync_rpc_roundtrips_parallel_limit() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let descriptor = actual_rpc::machine_daemon_rpc_service_descriptor();
            let method = descriptor
                .methods
                .iter()
                .find(|method| method.method_name == "sync")
                .unwrap();
            assert_ne!(
                vox_types::SchemaSendTracker::plan_for_method_args(method)
                    .unwrap()
                    .to_payload()
                    .0,
                Vec::new()
            );
            for parallel in [0, 3] {
                let (client_link, server_link) = vox::memory_link_pair(16);
                let server = tokio::spawn(async move {
                    vox::acceptor_on(server_link)
                        .on_lane(MachineDaemonRpcDispatcher::new(Service {
                            expected_sync_parallel: parallel,
                        }))
                        .establish_connection()
                        .await
                        .unwrap()
                });
                let client = vox::initiator_on(client_link)
                    .establish::<MachineDaemonRpcClient>()
                    .await
                    .unwrap();
                let _guard = server.await.unwrap();
                let (progress_tx, mut progress_rx) = vox::channel::<sync::SyncProgressEvent>();
                let progress = tokio::spawn(async move {
                    let event = progress_rx.recv().await.unwrap().expect("progress event");
                    assert_eq!(
                        event.get(),
                        &sync::SyncProgressEvent::DriveProgress {
                            drive_letter: DriveLetter::C,
                            phase: sync::SyncDrivePhase::BuildingSearchIndex,
                            completed: 50,
                            total: 100,
                            unit: String::from("rows"),
                            detail: Some(String::from("indexing rows")),
                        }
                    );
                    assert!(progress_rx.recv().await.unwrap().is_none());
                });
                let (logs_tx, mut logs_rx) = vox::channel::<DaemonLogWireEvent>();
                let logs = tokio::spawn(async move {
                    assert!(logs_rx.recv().await.unwrap().is_none());
                });
                let plan = sync::SyncPlan {
                    parallel: parallel.into(),
                    drive_letter_pattern: "CD".parse().unwrap(),
                    ..Default::default()
                };
                let (_cancel_tx, cancel_rx) = vox::channel::<u8>();
                client
                    .sync(plan, progress_tx, logs_tx, cancel_rx)
                    .await
                    .unwrap();
                progress.await.unwrap();
                logs.await.unwrap();
            }
        })
        .await
        .expect("sync RPC must complete without a daemon service or drive access");
    }

    #[tokio::test]
    async fn actual_usn_journal_rpc_roundtrips_drive_letters() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (client_link, server_link) = vox::memory_link_pair(16);
            let server = tokio::spawn(async move {
                vox::acceptor_on(server_link)
                    .on_lane(MachineDaemonRpcDispatcher::new(Service::default()))
                    .establish_connection()
                    .await
                    .unwrap()
            });
            let client = vox::initiator_on(client_link)
                .establish::<MachineDaemonRpcClient>()
                .await
                .unwrap();
            let _guard = server.await.unwrap();
            let (logs_tx, mut logs_rx) = vox::channel::<DaemonLogWireEvent>();
            let logs = tokio::spawn(async move {
                assert!(logs_rx.recv().await.unwrap().is_none());
            });
            let result = client
                .query_usn_journal(
                    UsnJournalRequest {
                        drive_letter: DriveLetter::C,
                    },
                    logs_tx,
                )
                .await
                .unwrap();
            assert_eq!(result.drive_letter, DriveLetter::C);
            assert_eq!(result.journal_id, Some(123));
            logs.await.unwrap();
        })
        .await
        .expect("USN journal RPC must complete without drive access");
    }

    #[test]
    fn actual_apply_signed_update_schema_is_valid() {
        let descriptor = actual_rpc::machine_daemon_rpc_service_descriptor();
        let update_method = descriptor
            .methods
            .iter()
            .find(|method| method.method_name == "apply_signed_update")
            .unwrap();
        assert_ne!(
            vox_types::SchemaSendTracker::plan_for_method_args(update_method)
                .unwrap()
                .to_payload()
                .0,
            Vec::new()
        );
        for shape in [
            ApplySignedUpdateRequest::SHAPE,
            ApplySignedUpdateResponse::SHAPE,
            teamy_mft::machine::update::SignedUpdateManifest::SHAPE,
        ] {
            assert_ne!(
                vox_types::SchemaSendTracker::plan_for_shape(shape)
                    .unwrap()
                    .to_payload()
                    .0,
                Vec::new()
            );
        }
    }

    #[tokio::test]
    async fn actual_query_batch_schema_and_rpc_roundtrip() {
        let descriptor = actual_rpc::machine_daemon_rpc_service_descriptor();
        let method = descriptor
            .methods
            .iter()
            .find(|method| method.method_name == "query_batch")
            .unwrap();
        assert_ne!(
            vox_types::SchemaSendTracker::plan_for_method_args(method)
                .unwrap()
                .to_payload()
                .0,
            Vec::new()
        );
        for shape in [
            BatchLookupMode::SHAPE,
            BatchLookupRequest::SHAPE,
            BatchLookupHit::SHAPE,
        ] {
            assert_ne!(
                vox_types::SchemaSendTracker::plan_for_shape(shape)
                    .unwrap()
                    .to_payload()
                    .0,
                Vec::new()
            );
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            let (client_link, server_link) = vox::memory_link_pair(16);
            let server = tokio::spawn(async move {
                vox::acceptor_on(server_link)
                    .on_lane(MachineDaemonRpcDispatcher::new(Service::default()))
                    .establish_connection()
                    .await
                    .unwrap()
            });
            let client = vox::initiator_on(client_link)
                .establish::<MachineDaemonRpcClient>()
                .await
                .unwrap();
            let _guard = server.await.unwrap();
            let (hits_tx, mut hits_rx) = vox::channel::<BatchLookupHit>();
            let (logs_tx, mut logs_rx) = vox::channel::<DaemonLogWireEvent>();
            let (_cancel_tx, cancel_rx) = vox::channel::<u8>();
            let hits = tokio::spawn(async move {
                let hit = hits_rx.recv().await.unwrap().unwrap().get().clone();
                assert!(hits_rx.recv().await.unwrap().is_none());
                hit
            });
            let logs = tokio::spawn(async move {
                assert!(logs_rx.recv().await.unwrap().is_none());
            });
            let request = BatchLookupRequest {
                needles: vec![String::from("dQw4w9WgXcQ")],
                mode: BatchLookupMode::BracketedToken,
                case_sensitive: true,
                ..Default::default()
            };
            let result = client
                .query_batch(request, hits_tx, logs_tx, cancel_rx)
                .await
                .unwrap();
            assert_eq!(result, correlation_id());
            assert_eq!(
                hits.await.unwrap(),
                BatchLookupHit {
                    needle_index: 0,
                    path: r"C:\Archive\Video [yt_dQw4w9WgXcQ].mkv".to_owned().into(),
                    has_deleted_entries: false,
                    frn: Some((2_u64 << 48) | 0x004d),
                    size_bytes: Some(12_345),
                    modified_unix_ms: Some(1_735_000_000_000),
                }
            );
            logs.await.unwrap();
        })
        .await
        .expect("query_batch RPC must complete without daemon/index access");
    }
}
