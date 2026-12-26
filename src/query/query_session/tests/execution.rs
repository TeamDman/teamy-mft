use super::*;

#[test]
fn published_session_reuses_cached_drive_entries() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    write_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: String::from(r"C:\Repos\app\Cargo.toml").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;

    let mut session = QuerySession {
        backend: super::QuerySessionBackend::Local,
        sync_dir: temp_dir.path().to_path_buf(),
        published_index_cache: std::collections::HashMap::new(),
    };

    let first = collect_visited_paths(&mut session, fixture_drive_plan("Cargo.toml"))?;
    let second = collect_visited_paths(&mut session, fixture_drive_plan("Repos"))?;

    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(session.published_index_cache.len(), 1);

    Ok(())
}

#[test]
fn daemon_session_still_uses_runtime_backend_selection() -> eyre::Result<()> {
    let session = QuerySession::daemon_rpc()?;
    assert_eq!(session.backend, super::QuerySessionBackend::DaemonRpc);
    Ok(())
}

#[test]
fn published_session_returns_no_rows_when_cancelled_before_query() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let temp_dir = tempfile::tempdir()?;
        write_drive_index(
            &temp_dir,
            DriveLetter::C,
            &[SearchIndexPathRow {
                path: String::from(r"C:\Repos\app\Cargo.toml").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            }],
        )?;

        let mut session = QuerySession {
            backend: super::QuerySessionBackend::Local,
            sync_dir: temp_dir.path().to_path_buf(),
            published_index_cache: std::collections::HashMap::new(),
        };
        let cancel = scope.clone();
        cancel.request_cancel("test cancellation");
        let mut visited = 0_usize;

        session.visit_rows(
            fixture_drive_plan("Cargo.toml"),
            &cancel,
            |_row| -> eyre::Result<ControlFlow<()>> {
                visited += 1;
                Ok(ControlFlow::Continue(()))
            },
        )?;

        assert_eq!(visited, 0);
        Ok(())
    })
}

#[test]
fn published_session_count_rows_matches_visited_rows() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let temp_dir = tempfile::tempdir()?;
        write_drive_index(
            &temp_dir,
            DriveLetter::C,
            &[
                SearchIndexPathRow {
                    path: String::from(r"C:\Repos\app\Cargo.toml").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                },
                SearchIndexPathRow {
                    path: String::from(r"C:\Repos\app\package.json").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                },
            ],
        )?;

        let mut session = QuerySession {
            backend: super::QuerySessionBackend::Local,
            sync_dir: temp_dir.path().to_path_buf(),
            published_index_cache: std::collections::HashMap::new(),
        };
        let mut visited = Vec::new();
        let cancel = scope.clone();
        session.visit_rows(
            fixture_drive_plan("Repos"),
            &cancel,
            |row| -> eyre::Result<ControlFlow<()>> {
                visited.push(row.path.to_string());
                Ok(ControlFlow::Continue(()))
            },
        )?;

        let count = {
            let mut count = 0_usize;
            session.visit_rows(
                fixture_drive_plan("Repos"),
                &cancel,
                |_row| -> eyre::Result<ControlFlow<()>> {
                    count += 1;
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            eyre::Ok(count)
        }?;

        assert_eq!(count, visited.len());
        assert_eq!(count, 2);
        Ok(())
    })
}

#[test]
fn published_session_visit_rows_respects_query_limit() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let temp_dir = tempfile::tempdir()?;
        write_drive_index(
            &temp_dir,
            DriveLetter::C,
            &[
                SearchIndexPathRow {
                    path: String::from(r"C:\Repos\app\Cargo.toml").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                },
                SearchIndexPathRow {
                    path: String::from(r"C:\Repos\app\package.json").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                },
            ],
        )?;

        let mut session = QuerySession {
            backend: super::QuerySessionBackend::Local,
            sync_dir: temp_dir.path().to_path_buf(),
            published_index_cache: std::collections::HashMap::new(),
        };
        let mut plan = fixture_drive_plan("Repos");
        plan.limit = 1_usize.into();
        let mut visited = 0_usize;
        let cancel = scope.clone();

        session.visit_rows(plan, &cancel, |_row| -> eyre::Result<ControlFlow<()>> {
            visited += 1;
            Ok(ControlFlow::Continue(()))
        })?;

        assert_eq!(visited, 1);
        Ok(())
    })
}

#[test]
fn published_session_visit_rows_emits_matching_rows() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    write_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: String::from(r"C:\Repos\app\Cargo.toml").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;

    let mut session = QuerySession {
        backend: super::QuerySessionBackend::Local,
        sync_dir: temp_dir.path().to_path_buf(),
        published_index_cache: std::collections::HashMap::new(),
    };
    let rows = collect_visited_paths(&mut session, fixture_drive_plan("Cargo.toml"))?;

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], r"C:\Repos\app\Cargo.toml");
    Ok(())
}
