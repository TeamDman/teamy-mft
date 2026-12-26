use super::*;

#[test]
fn live_query_filters_projected_paths_by_query_text() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let mut graph = base_graph();
        graph.reconcile_record(
            11,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("music.flac"),
                    is_deleted: false,
                }],
            },
        )?;
        let mut state = state_from_graph(cache_dir.path(), DriveLetter::C, graph, &[]);
        let cancel = scope.clone();

        let rows = state
            .query(&QueryPlan::new("music"), &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\music.flac");
        assert!(state.overlay_index_bytes_cache.is_some());
        Ok(())
    })
}

#[test]
fn live_query_cancelled_before_index_query_returns_no_rows() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let mut state = state_from_graph(cache_dir.path(), DriveLetter::C, base_graph(), &[]);
        let cancel = scope.clone();
        cancel.request_cancel("test cancellation");

        let rows = state
            .query(&QueryPlan::new("alpha"), &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows, Vec::new());
        assert!(state.overlay_index_bytes_cache.is_none());
        Ok(())
    })
}

#[test]
fn live_query_limit_applies_after_deleted_filtering() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let mut graph = base_graph();
        graph.apply_event(&event(
            10,
            5,
            100,
            "alpha.txt",
            USN_REASON_FILE_DELETE,
            false,
        ))?;
        graph.reconcile_record(
            11,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("beta.txt"),
                    is_deleted: false,
                }],
            },
        )?;
        let mut state = state_from_graph(cache_dir.path(), DriveLetter::C, graph, &[]);
        let request = QueryPlan {
            limit: QueryLimit::from(1),
            ..QueryPlan::new(".txt>")
        };
        let cancel = scope.clone();

        let rows = state
            .query(&request, &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\beta.txt");
        assert!(!rows[0].has_deleted_entries);
        Ok(())
    })
}

#[test]
fn live_query_only_deleted_preserves_deleted_state_filtering() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let mut graph = base_graph();
        graph.apply_event(&event(
            10,
            5,
            100,
            "alpha.txt",
            USN_REASON_FILE_DELETE,
            false,
        ))?;
        graph.reconcile_record(
            11,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("beta.txt"),
                    is_deleted: false,
                }],
            },
        )?;
        let mut state = state_from_graph(cache_dir.path(), DriveLetter::C, graph, &[]);
        let request = QueryPlan {
            only_deleted: true,
            ..QueryPlan::new(".txt>")
        };
        let cancel = scope.clone();

        let rows = state
            .query(&request, &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), r"C:\alpha.txt");
        assert!(rows[0].has_deleted_entries);
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn live_query_returns_request_invalid_for_unresolvable_scope() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let drive_letter = drive_letter_from_path(cache_dir.path());
        let mut state = state_from_graph(cache_dir.path(), drive_letter, base_graph(), &[]);
        let missing_scope = cache_dir.path().join("missing-scope-dir");

        let error = state
            .query(
                &QueryPlan {
                    r#in: vec![missing_scope.to_string_lossy().into_owned()],
                    ..QueryPlan::new("alpha")
                },
                &scope,
            )
            .expect_err("missing scope should be rejected");

        assert_eq!(error.kind, MachineErrorKind::RequestInvalid);
        assert!(error.message.contains("Failed resolving query scope"));
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn live_query_returns_request_invalid_for_invalid_explicit_filter_rule() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let drive_letter = drive_letter_from_path(cache_dir.path());
        let mut state = state_from_graph(cache_dir.path(), drive_letter, base_graph(), &[]);

        let error = state
            .query(
                &QueryPlan {
                    filter_rules: vec![crate::query::QueryFilterRuleLine::parse("INCLUDE [")?],
                    ..QueryPlan::new("alpha")
                },
                &scope,
            )
            .expect_err("invalid explicit filter rules should be rejected as invalid request");

        assert_eq!(error.kind, MachineErrorKind::RequestInvalid);
        assert!(
            error.message.contains("invalid glob pattern"),
            "unexpected invalid request message: {}",
            error.message
        );
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn live_query_preserves_directory_scope_filtering_against_canonical_paths() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let fixture_dir = tempfile::tempdir()?;
        let cache_dir = tempfile::tempdir()?;
        let scope_dir = fixture_dir.path().join("repo");
        let nested_file = scope_dir.join("music").join("song.mp3");
        let sibling_file = fixture_dir.path().join("repo2").join("song.mp3");

        std::fs::create_dir_all(
            nested_file
                .parent()
                .expect("nested file should have a parent directory"),
        )?;
        std::fs::create_dir_all(
            sibling_file
                .parent()
                .expect("sibling file should have a parent directory"),
        )?;
        std::fs::write(&nested_file, [])?;
        std::fs::write(&sibling_file, [])?;

        let scope_dir = dunce::canonicalize(&scope_dir)?;
        let nested_file = dunce::canonicalize(&nested_file)?;
        let sibling_file = dunce::canonicalize(&sibling_file)?;
        let drive_letter = drive_letter_from_path(&scope_dir);
        let graph = graph_from_file_paths(&[nested_file.as_path(), sibling_file.as_path()]);
        let mut state = state_from_graph(cache_dir.path(), drive_letter, graph, &[]);
        let request = QueryPlan {
            r#in: vec![scope_dir.to_string_lossy().into_owned()],
            ..QueryPlan::new(".mp3>")
        };
        let cancel = scope.clone();

        let rows = state
            .query(&request, &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), nested_file.to_string_lossy());
        Ok(())
    })
}

#[cfg(windows)]
#[test]
fn live_query_preserves_exact_file_scope_filtering_against_canonical_paths() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let fixture_dir = tempfile::tempdir()?;
        let cache_dir = tempfile::tempdir()?;
        let scope_file = fixture_dir.path().join("track.flac");
        let other_file = fixture_dir.path().join("track.flac.bak");

        std::fs::write(&scope_file, [])?;
        std::fs::write(&other_file, [])?;

        let scope_file = dunce::canonicalize(&scope_file)?;
        let other_file = dunce::canonicalize(&other_file)?;
        let drive_letter = drive_letter_from_path(&scope_file);
        let graph = graph_from_file_paths(&[scope_file.as_path(), other_file.as_path()]);
        let mut state = state_from_graph(cache_dir.path(), drive_letter, graph, &[]);
        let request = QueryPlan {
            r#in: vec![scope_file.to_string_lossy().into_owned()],
            ..QueryPlan::new("track")
        };
        let cancel = scope.clone();

        let rows = state
            .query(&request, &cancel)
            .map_err(|error| eyre::eyre!(error.message))?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.as_str(), scope_file.to_string_lossy());
        Ok(())
    })
}

#[test]
fn live_query_preserves_filtered_row_semantics() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let cache_dir = tempfile::tempdir()?;
        let filter_rules = vec![crate::query::QueryFilterRuleLine::parse(
            r"EXCLUDE C:\filtered_music.txt",
        )?];

        let mut graph = base_graph();
        graph.reconcile_record(
            11,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("filtered_music.txt"),
                    is_deleted: false,
                }],
            },
        )?;
        graph.reconcile_record(
            12,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("visible_music.txt"),
                    is_deleted: false,
                }],
            },
        )?;

        let mut state = state_from_graph(cache_dir.path(), DriveLetter::C, graph, &[]);
        let cancel = scope.clone();

        let default_rows = state
            .query(
                &QueryPlan {
                    filter_rules: filter_rules.clone(),
                    ..QueryPlan::new("music")
                },
                &cancel,
            )
            .map_err(|error| eyre::eyre!(error.message.clone()))?;
        assert_eq!(
            default_rows
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            vec![r"C:\visible_music.txt"]
        );
        assert!(default_rows.iter().all(|row| !row.is_filtered));

        let show_filtered_rows = state
            .query(
                &QueryPlan {
                    filter_rules: filter_rules.clone(),
                    show_filtered: true,
                    ..QueryPlan::new("music")
                },
                &cancel,
            )
            .map_err(|error| eyre::eyre!(error.message.clone()))?;
        assert_eq!(
            show_filtered_rows
                .iter()
                .map(|row| (row.path.as_str(), row.is_filtered))
                .collect::<Vec<_>>(),
            vec![
                (r"C:\filtered_music.txt", true),
                (r"C:\visible_music.txt", false),
            ]
        );

        let only_filtered_rows = state
            .query(
                &QueryPlan {
                    filter_rules,
                    only_filtered: true,
                    ..QueryPlan::new("music")
                },
                &cancel,
            )
            .map_err(|error| eyre::eyre!(error.message.clone()))?;
        assert_eq!(only_filtered_rows.len(), 1);
        assert_eq!(
            only_filtered_rows[0].path.as_str(),
            r"C:\filtered_music.txt"
        );
        assert!(only_filtered_rows[0].is_filtered);
        Ok(())
    })
}
