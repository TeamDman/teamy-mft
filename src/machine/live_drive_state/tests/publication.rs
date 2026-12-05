use super::*;
use crate::machine::daemon_log::DaemonLogLevel;
use crate::machine::daemon_log::DaemonTraceLayer;
use crate::machine::daemon_log::snapshot_for_correlation;
use crate::machine::ipc::CorrelationId;
use tracing_subscriber::prelude::*;

#[test]
fn overlay_flush_logs_start_and_completion_in_order() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let correlation_id = CorrelationId::new();
        let subscriber = tracing_subscriber::registry().with(DaemonTraceLayer);
        tracing::subscriber::with_default(subscriber, || {
            let _span = tracing::info_span!(
                "daemon_rpc",
                correlation_id = %correlation_id,
                rpc_method = "sync"
            )
            .entered();
            state.flush_published(&scope)
        })?;

        let events = snapshot_for_correlation(&correlation_id)
            .into_iter()
            .filter(|event| event.level == DaemonLogLevel::Info)
            .collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .map(|event| event.message.as_str())
                .collect::<Vec<_>>(),
            [
                "Flushing overlay index and checkpoint",
                "Flushed overlay index and checkpoint",
            ]
        );
        assert!(
            events[1]
                .fields
                .iter()
                .any(|field| field.key == "elapsed_ms")
        );
        Ok(())
    })
}

#[test]
fn restart_uses_index_without_raw_mft_or_json_checkpoint() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let paths = state.paths.clone();
        assert!(!paths.mft_path.exists());
        assert!(!paths.checkpoint_path.exists());
        drop(state);
        let mut resumed = resume_published(cache.path(), paths, &scope)?;
        assert_eq!(resumed.current_next_usn(), 100);
        assert_eq!(resumed.snapshot_usn(), 100);
        assert_eq!(resumed.current_graph, base_graph());
        let rows = resumed
            .query(&QueryPlan::new("alpha"), &scope)
            .map_err(|error| eyre::eyre!(error.message))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\alpha.txt");
        Ok(())
    })
}

#[test]
fn published_overlay_keeps_graph_paths_and_cursor_atomic_despite_stale_json() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        state.apply_batch(
            UsnReadBatch {
                next_usn: 102,
                events: vec![
                    event(10, 5, 100, "alpha.txt", USN_REASON_RENAME_OLD_NAME, false),
                    event(10, 5, 101, "beta.txt", USN_REASON_RENAME_NEW_NAME, false),
                ],
            },
            &scope,
            |_| unreachable!("rename pair does not need native reconciliation"),
        )?;
        state.flush_published(&scope)?;
        let paths = state.paths.clone();
        let persisted = std::fs::read(&paths.overlay_index_path)?;
        let Some(IndexState::Overlay(delta)) = SearchIndexBytes::new(&persisted).state()? else {
            panic!("overlay must carry replay state");
        };
        assert_eq!(delta.journal.unwrap().next_usn, 102);
        assert_eq!(delta.records[&10], state.current_graph.records()[&10]);
        let stale_checkpoint = PublishedCheckpoint {
            journal_id: Some(999),
            snapshot_usn: Some(0),
            last_usn: Some(0),
            ..PublishedCheckpoint::empty(DriveLetter::C, SEARCH_INDEX_VERSION)
        };
        super::save_checkpoint(&paths.checkpoint_path, &stale_checkpoint)?;
        drop(state);
        let mut resumed = resume_published(cache.path(), paths.clone(), &scope)?;
        assert_eq!(resumed.current_next_usn(), 102);
        assert_eq!(resumed.published_last_usn(), 102);
        let request = QueryPlan {
            include_deleted: true,
            ..QueryPlan::new(".txt>")
        };
        let rows = resumed
            .query(&request, &scope)
            .map_err(|error| eyre::eyre!(error.message))?;
        assert_eq!(
            rows.iter()
                .map(|row| (row.path.as_str(), row.has_deleted_entries))
                .collect::<Vec<_>>(),
            vec![(r"C:\alpha.txt", true), (r"C:\beta.txt", false)]
        );
        std::fs::remove_file(&paths.checkpoint_path)?;
        drop(resumed);
        assert_eq!(
            resume_published(cache.path(), paths, &scope)?.current_next_usn(),
            102
        );
        Ok(())
    })
}

#[test]
fn overlay_from_different_base_generation_is_ignored_on_resume() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let paths = state.paths.clone();
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
            &[SearchIndexPathRow {
                path: r"C:\alpha.txt".into(),
                has_deleted_entries: true,
            }],
        )?
        .with_state(IndexState::Overlay(IndexedDriveDelta {
            base_generation: Uuid::from_u128(999),
            journal: Some(IndexedJournalCursor {
                next_usn: 900,
                ..state.cursor
            }),
            records: FxHashMap::default(),
        }))
        .write_to_path(&paths.overlay_index_path)?;
        drop(state);
        let mut resumed = resume_published(cache.path(), paths, &scope)?;
        assert_eq!(resumed.current_next_usn(), 100);
        assert!(resumed.delta_records.is_empty());
        assert!(resumed.overlay_rows.is_empty());
        assert_eq!(
            resumed
                .query(&QueryPlan::new("alpha"), &scope)
                .map_err(|error| eyre::eyre!(error.message))?
                .len(),
            1
        );
        Ok(())
    })
}

#[test]
fn failed_publication_leaves_durable_cursor_at_previous_overlay() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        state.flush_published(&scope)?;
        let durable = std::fs::read(&state.paths.overlay_index_path)?;
        state.apply_batch(
            UsnReadBatch {
                next_usn: 101,
                events: vec![event(
                    10,
                    5,
                    100,
                    "alpha.txt",
                    USN_REASON_FILE_DELETE,
                    false,
                )],
            },
            &scope,
            |_| unreachable!(),
        )?;
        let temp = state
            .paths
            .overlay_index_path
            .with_extension(super::OVERLAY_SEARCH_INDEX_TEMP_FILE_EXTENSION);
        std::fs::create_dir(&temp)?;
        let _error = state.flush_published(&scope).unwrap_err();
        assert_eq!(state.published_last_usn(), 100);
        assert!(state.published_dirty());
        assert_eq!(std::fs::read(&state.paths.overlay_index_path)?, durable);
        let paths = state.paths.clone();
        drop(state);
        assert_eq!(
            resume_published(cache.path(), paths, &scope)?.current_next_usn(),
            100
        );
        Ok(())
    })
}

#[test]
fn external_overlay_publication_refreshes_loaded_graph_paths_and_cursor() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut loaded = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let mut publisher = resume_published(cache.path(), loaded.paths.clone(), &scope)?;
        let initial = loaded
            .query(&QueryPlan::new("alpha"), &scope)
            .map_err(|error| eyre::eyre!(error.message))?;
        assert_eq!(initial.len(), 1);
        publisher.apply_batch(
            UsnReadBatch {
                next_usn: 101,
                events: vec![event(11, 5, 100, "beta.txt", USN_REASON_FILE_CREATE, false)],
            },
            &scope,
            |_| unreachable!(),
        )?;
        publisher.flush_published(&scope)?;
        loaded.refresh_published_state(&scope)?;
        assert_eq!(loaded.current_next_usn(), 101);
        assert_eq!(loaded.current_graph, publisher.current_graph);
        let rows = loaded
            .query(&QueryPlan::new("beta"), &scope)
            .map_err(|error| eyre::eyre!(error.message))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\beta.txt");
        assert!(!loaded.paths.mft_path.exists());
        Ok(())
    })
}

#[test]
fn publication_during_decode_keeps_captured_indexes_and_reloads_on_refresh() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut publisher = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        publisher.apply_batch(
            UsnReadBatch {
                next_usn: 101,
                events: vec![event(11, 5, 100, "beta.txt", USN_REASON_FILE_CREATE, false)],
            },
            &scope,
            |_| unreachable!(),
        )?;
        publisher.flush_published(&scope)?;
        let indexes = PublishedDriveIndexes::open(publisher.paths.clone(), &scope)?;

        publisher.apply_batch(
            UsnReadBatch {
                next_usn: 102,
                events: vec![event(
                    12,
                    5,
                    101,
                    "gamma.txt",
                    USN_REASON_FILE_CREATE,
                    false,
                )],
            },
            &scope,
            |_| unreachable!(),
        )?;
        publisher.flush_published(&scope)?;

        let mut loaded = LiveDriveState::resume_from_indexes(cache.path(), indexes, &scope)?;
        assert_eq!(loaded.current_next_usn(), 101);
        assert_eq!(loaded.query(&QueryPlan::new("beta"), &scope)?.len(), 1);
        assert_eq!(loaded.query(&QueryPlan::new("gamma"), &scope)?, Vec::new());
        let durable = std::fs::read(&publisher.paths.overlay_index_path)?;
        let _error = loaded.flush_published(&scope).unwrap_err();
        assert_eq!(std::fs::read(&publisher.paths.overlay_index_path)?, durable);

        loaded.refresh_published_state(&scope)?;
        assert_eq!(loaded.current_next_usn(), 102);
        assert_eq!(loaded.current_graph, publisher.current_graph);
        assert_eq!(loaded.query(&QueryPlan::new("gamma"), &scope)?.len(), 1);
        Ok(())
    })
}

#[test]
fn external_base_replacement_refreshes_while_old_base_mapping_is_alive() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let loaded = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let indexes = PublishedDriveIndexes::open(loaded.paths.clone(), &scope)?;
        let mut graph = base_graph();
        graph.apply_event(&event(
            10,
            5,
            100,
            "alpha.txt",
            USN_REASON_RENAME_OLD_NAME,
            false,
        ))?;
        graph.apply_event(&event(
            10,
            5,
            101,
            "gamma.txt",
            USN_REASON_RENAME_NEW_NAME,
            false,
        ))?;
        let rows = graph.project_rows(&scope)?;
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(
                DriveLetter::C,
                Information::new::<byte>(456),
                u64::try_from(rows.len())?,
            ),
            &rows,
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation: Uuid::from_u128(2),
            journal: Some(IndexedJournalCursor {
                next_usn: 200,
                ..loaded.cursor
            }),
            graph: graph.clone(),
        }))
        .write_to_path(&loaded.paths.base_index_path)?;
        let mut loaded = LiveDriveState::resume_from_indexes(cache.path(), indexes, &scope)?;
        assert_eq!(loaded.generation, Uuid::from_u128(1));
        assert_eq!(loaded.current_next_usn(), 100);
        assert_eq!(loaded.query(&QueryPlan::new("alpha"), &scope)?.len(), 1);
        assert_eq!(loaded.query(&QueryPlan::new("gamma"), &scope)?, Vec::new());
        loaded.refresh_published_state(&scope)?;
        assert_eq!(loaded.generation, Uuid::from_u128(2));
        assert_eq!(loaded.current_next_usn(), 200);
        assert_eq!(loaded.snapshot_usn(), 200);
        assert_eq!(loaded.current_graph, graph);
        assert_eq!(
            loaded
                .query(&QueryPlan::new("alpha"), &scope)
                .map_err(|error| eyre::eyre!(error.message))?,
            Vec::new()
        );
        let rows = loaded
            .query(&QueryPlan::new("gamma"), &scope)
            .map_err(|error| eyre::eyre!(error.message))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\gamma.txt");
        Ok(())
    })
}

#[test]
fn stale_dirty_state_cannot_overwrite_new_external_publication() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut stale = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        let mut publisher = resume_published(cache.path(), stale.paths.clone(), &scope)?;
        stale.apply_batch(
            UsnReadBatch {
                next_usn: 101,
                events: vec![event(
                    11,
                    5,
                    100,
                    "stale.txt",
                    USN_REASON_FILE_CREATE,
                    false,
                )],
            },
            &scope,
            |_| unreachable!(),
        )?;
        publisher.apply_batch(
            UsnReadBatch {
                next_usn: 102,
                events: vec![event(
                    12,
                    5,
                    101,
                    "published.txt",
                    USN_REASON_FILE_CREATE,
                    false,
                )],
            },
            &scope,
            |_| unreachable!(),
        )?;
        publisher.flush_published(&scope)?;
        let durable_bytes = std::fs::read(&stale.paths.overlay_index_path)?;
        let _error = stale.flush_published(&scope).unwrap_err();
        assert_eq!(
            std::fs::read(&stale.paths.overlay_index_path)?,
            durable_bytes
        );
        assert!(stale.published_dirty());
        stale.refresh_published_state(&scope)?;
        assert_eq!(stale.current_next_usn(), 102);
        assert!(!stale.published_dirty());
        assert_eq!(stale.current_graph, publisher.current_graph);
        assert_eq!(
            stale
                .query(&QueryPlan::new("stale"), &scope)
                .map_err(|error| eyre::eyre!(error.message))?,
            Vec::new()
        );
        assert_eq!(
            stale
                .query(&QueryPlan::new("published"), &scope)
                .map_err(|error| eyre::eyre!(error.message))?
                .len(),
            1
        );
        Ok(())
    })
}
