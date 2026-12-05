use super::*;

#[test]
fn active_cursor_validation_rejects_gaps() {
    let error = JournalCursor {
        journal_id: 5,
        first_usn: 0,
        next_usn: 120,
        lowest_valid_usn: 111,
        max_usn: 999,
    }
    .validate_applied(DriveLetter::C, 5, 110)
    .expect_err("gap should be rejected");
    assert!(error.to_string().contains("replay gap"));
}

#[test]
fn journal_retention_rejects_expired_active_cursor() {
    let error = JournalCursor {
        journal_id: 5,
        first_usn: 101,
        next_usn: 120,
        lowest_valid_usn: 0,
        max_usn: 999,
    }
    .validate_applied(DriveLetter::C, 5, 100)
    .expect_err("an active graph must not skip journal history lost after its last refresh");

    let message = error.to_string();
    assert!(message.contains("replay gap"), "{message}");
    assert!(message.contains("applied_usn=100"), "{message}");
    assert!(message.contains("first readable USN=101"), "{message}");
}

#[test]
fn journal_retention_allows_active_cursor_after_an_older_snapshot() -> eyre::Result<()> {
    JournalCursor {
        journal_id: 5,
        first_usn: 101,
        next_usn: 120,
        lowest_valid_usn: 0,
        max_usn: 999,
    }
    .validate_applied(DriveLetter::C, 5, 110)
}

#[test]
fn journal_retention_allows_cursor_at_first_readable_usn() -> eyre::Result<()> {
    let cursor = JournalCursor {
        journal_id: 5,
        first_usn: 100,
        next_usn: 120,
        lowest_valid_usn: 0,
        max_usn: 999,
    };
    cursor.validate_applied(DriveLetter::C, 5, 100)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "compares incremental topology, query output, replay and restart in one scenario"
)]
fn incremental_directory_rename_and_hard_links_match_full_projection_and_survive_restart()
-> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut graph = base_graph();
        graph.reconcile_record(
            20,
            IndexedFileRecord {
                is_directory: true,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: "docs".into(),
                    is_deleted: false,
                }],
            },
        )?;
        graph.reconcile_record(
            21,
            IndexedFileRecord {
                is_directory: false,
                links: vec![
                    IndexedFileLink {
                        parent_frn: 20,
                        name: "report.txt".into(),
                        is_deleted: false,
                    },
                    IndexedFileLink {
                        parent_frn: 5,
                        name: "alias.txt".into(),
                        is_deleted: false,
                    },
                ],
            },
        )?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, graph, &[]);
        let replacement = IndexedFileRecord {
            is_directory: false,
            links: vec![
                IndexedFileLink {
                    parent_frn: 20,
                    name: "report.txt".into(),
                    is_deleted: false,
                },
                IndexedFileLink {
                    parent_frn: 5,
                    name: "second-alias.txt".into(),
                    is_deleted: false,
                },
            ],
        };
        let batch = UsnReadBatch {
            next_usn: 103,
            events: vec![
                event(20, 5, 100, "docs", USN_REASON_RENAME_OLD_NAME, true),
                event(20, 5, 101, "archive", USN_REASON_RENAME_NEW_NAME, true),
                event(
                    21,
                    5,
                    102,
                    "second-alias.txt",
                    USN_REASON_HARD_LINK_CHANGE,
                    false,
                ),
            ],
        };
        let mut reconciliations = 0;
        state.apply_batch(batch.clone(), &scope, |frn| {
            assert_eq!(frn, 21);
            reconciliations += 1;
            Ok(Some(replacement.clone()))
        })?;
        assert_eq!(reconciliations, 1);
        let expected = state
            .current_graph
            .project_rows(&scope)?
            .into_iter()
            .filter(|row| {
                Path::new(row.path.as_str())
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
            })
            .map(|row| (row.path, row.has_deleted_entries))
            .collect::<BTreeMap<_, _>>();
        let request = QueryPlan {
            include_deleted: true,
            ..QueryPlan::new(".txt>")
        };
        let actual = state
            .query(&request, &scope)
            .map_err(|error| eyre::eyre!(error.message))?
            .into_iter()
            .map(|row| (row.path, row.has_deleted_entries))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, expected);
        let before_replay = state.current_graph.clone();
        assert!(
            state
                .apply_batch(batch, &scope, |_| unreachable!(
                    "replayed events need no reconciliation"
                ))?
                .is_empty()
        );
        assert_eq!(state.current_graph, before_replay);
        state.flush_published(&scope)?;
        let paths = state.paths.clone();
        drop(state);
        let mut resumed = resume_published(cache.path(), paths, &scope)?;
        assert_eq!(resumed.current_graph, before_replay);
        let actual = resumed
            .query(&request, &scope)
            .map_err(|error| eyre::eyre!(error.message))?
            .into_iter()
            .map(|row| (row.path, row.has_deleted_entries))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, expected);
        Ok(())
    })
}

#[test]
fn failed_batch_rolls_back_graph_paths_cache_and_applied_cursor() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        state.flush_published(&scope)?;
        let durable = std::fs::read(&state.paths.overlay_index_path)?;
        let graph = state.current_graph.clone();
        let cache_before = state.overlay_index_bytes_cache.clone();
        let _error = state
            .apply_batch(
                UsnReadBatch {
                    next_usn: 102,
                    events: vec![
                        event(11, 5, 100, "valid.txt", USN_REASON_FILE_CREATE, false),
                        event(12, 5, 101, "invalid\\name", USN_REASON_FILE_CREATE, false),
                    ],
                },
                &scope,
                |_| unreachable!(),
            )
            .unwrap_err();
        assert_eq!(state.current_graph, graph);
        assert_eq!(state.current_next_usn(), 100);
        assert!(state.overlay_rows.is_empty());
        assert!(state.delta_records.is_empty());
        assert_eq!(state.overlay_index_bytes_cache, cache_before);
        assert!(!state.published_dirty());
        let _error = state
            .apply_batch(
                UsnReadBatch {
                    next_usn: 101,
                    events: vec![event(
                        10,
                        5,
                        100,
                        "alpha.txt",
                        USN_REASON_HARD_LINK_CHANGE,
                        false,
                    )],
                },
                &scope,
                |_| eyre::bail!("native read failed"),
            )
            .unwrap_err();
        assert_eq!(state.current_graph, graph);
        assert_eq!(state.current_next_usn(), 100);
        assert_eq!(std::fs::read(&state.paths.overlay_index_path)?, durable);
        Ok(())
    })
}

#[test]
fn cancellation_during_native_reconciliation_preserves_applied_and_durable_state()
-> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        state.flush_published(&scope)?;
        let durable = std::fs::read(&state.paths.overlay_index_path)?;
        let graph = state.current_graph.clone();
        let cache_before = state.overlay_index_bytes_cache.clone();
        let cancellation = scope.clone();
        let _error = state
            .apply_batch(
                UsnReadBatch {
                    next_usn: 101,
                    events: vec![event(
                        10,
                        5,
                        100,
                        "alpha.txt",
                        USN_REASON_HARD_LINK_CHANGE,
                        false,
                    )],
                },
                &scope,
                |_| {
                    cancellation.request_cancel("cancel native reconciliation test");
                    Ok(Some(IndexedFileRecord {
                        is_directory: false,
                        links: Vec::new(),
                    }))
                },
            )
            .unwrap_err();
        assert_eq!(state.current_graph, graph);
        assert_eq!(state.current_next_usn(), 100);
        assert_eq!(state.overlay_index_bytes_cache, cache_before);
        assert!(state.overlay_rows.is_empty());
        assert!(state.delta_records.is_empty());
        assert!(!state.published_dirty());
        assert_eq!(std::fs::read(&state.paths.overlay_index_path)?, durable);
        Ok(())
    })
}

#[test]
fn overlay_cursor_must_continue_same_volume_and_journal() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        for cursor in [
            IndexedJournalCursor {
                volume_serial_number: 88,
                ..state.cursor
            },
            IndexedJournalCursor {
                journal_id: 99,
                ..state.cursor
            },
            IndexedJournalCursor {
                next_usn: 99,
                ..state.cursor
            },
        ] {
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 0),
                &[],
            )?
            .with_state(IndexState::Overlay(IndexedDriveDelta {
                base_generation: state.generation,
                journal: Some(cursor),
                records: FxHashMap::default(),
            }))
            .write_to_path(&state.paths.overlay_index_path)?;
            let error = resume_published(cache.path(), state.paths.clone(), &scope).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("does not continue its base index")
            );
        }
        Ok(())
    })
}

#[test]
fn cursor_only_overlay_resumes_without_replaying_expired_snapshot_history() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache = tempfile::tempdir()?;
        let mut state = state_from_graph(cache.path(), DriveLetter::C, base_graph(), &[]);
        state.apply_batch(
            UsnReadBatch {
                next_usn: 150,
                events: Vec::new(),
            },
            &scope,
            |_| unreachable!(),
        )?;
        state.flush_published(&scope)?;
        let paths = state.paths.clone();
        drop(state);
        let resumed = resume_published(cache.path(), paths, &scope)?;
        assert_eq!(resumed.snapshot_usn(), 100);
        assert_eq!(resumed.current_next_usn(), 150);
        assert!(resumed.overlay_rows.is_empty());
        assert!(resumed.delta_records.is_empty());
        JournalCursor {
            journal_id: 5,
            first_usn: 140,
            lowest_valid_usn: 140,
            next_usn: 160,
            max_usn: 999,
        }
        .validate_applied(DriveLetter::C, 5, resumed.current_next_usn())?;
        Ok(())
    })
}
