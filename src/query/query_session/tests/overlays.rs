use super::*;

#[test]
fn published_session_overlay_rows_override_cached_base_rows() -> eyre::Result<()> {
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
        write_overlay_drive_index(
            &temp_dir,
            DriveLetter::C,
            &[SearchIndexPathRow {
                path: String::from(r"C:\Repos\app\Cargo.toml").into(),
                has_deleted_entries: true,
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
        let mut plan = fixture_drive_plan("Cargo.toml");
        plan.include_deleted = true;
        let mut rows = Vec::new();
        let cancel = scope.clone();

        session.visit_rows(plan, &cancel, |row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path.to_string(), r"C:\Repos\app\Cargo.toml");
        assert!(rows[0].has_deleted_entries);
        Ok(())
    })
}

#[test]
fn cached_overlay_state_wins_before_deleted_visibility() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        for overlay_deleted in [false, true] {
            let temp_dir = tempfile::tempdir()?;
            write_drive_index(
                &temp_dir,
                DriveLetter::C,
                &[SearchIndexPathRow {
                    path: r"C:\cache\CACHEDIR.TAG".into(),
                    has_deleted_entries: !overlay_deleted,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?;
            write_overlay_drive_index(
                &temp_dir,
                DriveLetter::C,
                &[SearchIndexPathRow {
                    path: r"C:\cache\CACHEDIR.TAG".into(),
                    has_deleted_entries: overlay_deleted,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?;
            let cache = super::CachedPublishedDriveQuery::load(
                DriveLetter::C,
                temp_dir.path(),
            )?;
            for (include_deleted, only_deleted) in [(false, false), (true, false), (false, true)] {
                let plan = QueryPlan {
                    include_deleted,
                    only_deleted,
                    ..QueryPlan::new("<CACHEDIR.TAG>")
                };
                let filter = crate::query::QueryRowFilter::new(&plan)?;
                let mut states = Vec::new();
                let _flow = cache.visit_rows(&plan, &filter, &scope, |row| {
                    states.push(row.has_deleted_entries);
                    Ok(ControlFlow::Continue(()))
                })?;
                let visible = if only_deleted {
                    overlay_deleted
                } else {
                    include_deleted || !overlay_deleted
                };
                assert_eq!(
                    states,
                    if visible { vec![overlay_deleted] } else { Vec::new() },
                    "overlay_deleted={overlay_deleted}, include_deleted={include_deleted}, only_deleted={only_deleted}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn published_queries_ignore_unrelated_overlay_generations() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let generation = Uuid::new_v4();
        for (base_has_state, overlay_generation, expected_deleted) in [
            (true, Some(generation), true),
            (true, Some(Uuid::new_v4()), false),
            (true, None, false),
            (false, Some(generation), false),
            (false, None, true),
        ] {
            let temp_dir = tempfile::tempdir()?;
            let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
            let root = IndexedFileRecord {
                is_directory: true,
                modified_unix_ms: None,
                size_bytes: None,
                links: Vec::new(),
            };
            let file = IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: "CACHEDIR.TAG".into(),
                    is_deleted: false,
                }],
            };
            let mut base = SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: r"C:\CACHEDIR.TAG".into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?;
            if base_has_state {
                base = base.with_state(IndexState::Base(IndexedDriveSnapshot {
                    generation,
                    journal: None,
                    graph: IndexedDriveGraph::from_records(
                        DriveLetter::C,
                        5,
                        [(5, root), (9, file.clone())].into_iter().collect(),
                    )?,
                }));
            }
            base.write_to_path(&paths.base_index_path)?;
            let mut overlay = SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: r"C:\CACHEDIR.TAG".into(),
                    has_deleted_entries: true,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?;
            if let Some(base_generation) = overlay_generation {
                let mut file = file;
                file.links[0].is_deleted = true;
                overlay = overlay.with_state(IndexState::Overlay(IndexedDriveDelta {
                    base_generation,
                    journal: None,
                    records: [(9, file)].into_iter().collect(),
                }));
            }
            overlay.write_to_path(&paths.overlay_index_path)?;
            let plan = QueryPlan {
                include_deleted: true,
                ..QueryPlan::new("<CACHEDIR.TAG>")
            };
            let filter = crate::query::QueryRowFilter::new(&plan)?;
            let cache = super::CachedPublishedDriveQuery::load(DriveLetter::C, temp_dir.path())?;
            let mut cached_states = Vec::new();
            let _flow = cache.visit_rows(&plan, &filter, &scope, |row| {
                cached_states.push(row.has_deleted_entries);
                Ok(ControlFlow::Continue(()))
            })?;
            let mut visitor_states = Vec::new();
            crate::query::visit_drive_search_index_rows(
                DriveLetter::C,
                temp_dir.path(),
                &plan,
                &[],
                true,
                false,
                |row| {
                    visitor_states.push(row.has_deleted_entries);
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            assert_eq!(cached_states, vec![expected_deleted]);
            assert_eq!(visitor_states, vec![expected_deleted]);
        }
        Ok(())
    })
}
