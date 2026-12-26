use super::visit_drive_search_index_rows;
use super::visit_matching_row_indices;
use super::visit_merged_parsed_search_index_rows;
use crate::cli::RecoveryCommand;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::query::QueryPlan;
use crate::query::QueryRule;
use crate::query::resolve_query_scopes;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::windows_utils::storage::DriveLetterPattern;
use rustc_hash::FxHashMap;
use std::ops::ControlFlow;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

#[test]
fn empty_stateful_overlay_preserves_base_stream_order_and_early_stop() -> eyre::Result<()> {
    let base = parse_index(&[
        SearchIndexPathRow {
            path: r"C:\zeta.txt".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: r"C:\alpha.txt".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ])?;
    let cursor = IndexedJournalCursor {
        volume_serial_number: 1,
        journal_id: 2,
        next_usn: 3,
    };
    let overlay_bytes = SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(123),
        0,
    ))
    .with_state(IndexState::Overlay(IndexedDriveDelta {
        base_generation: Uuid::from_u128(1),
        journal: Some(cursor),
        records: FxHashMap::default(),
    }))
    .into_inner()?;
    let overlay = SearchIndexBytes::new(&overlay_bytes).parse_trusted_for_query()?;
    assert_eq!(
        SearchIndexBytes::new(&overlay_bytes).journal_cursor()?,
        Some(cursor)
    );

    for overlay in [None, Some(&overlay)] {
        let mut visited = Vec::new();
        let (loaded_rows, flow) = visit_merged_parsed_search_index_rows(
            &base,
            overlay,
            &QueryPlan::single_rule(QueryRule::MatchAll),
            &[],
            None,
            |row| {
                visited.push(row.path);
                Ok(ControlFlow::Break(()))
            },
        )?;
        assert_eq!(loaded_rows, 2);
        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(visited, vec![r"C:\zeta.txt"]);
    }
    Ok(())
}

#[test]
fn visitor_overlay_state_wins_before_deleted_visibility() -> eyre::Result<()> {
    for overlay_deleted in [false, true] {
        let temp = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        for (path, deleted) in [
            (&paths.base_index_path, !overlay_deleted),
            (&paths.overlay_index_path, overlay_deleted),
        ] {
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: r"C:\cache\CACHEDIR.TAG".into(),
                    has_deleted_entries: deleted,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?
            .write_to_path(path)?;
        }
        for (include_deleted, only_deleted) in [(false, false), (true, false), (false, true)] {
            let plan = QueryPlan {
                include_deleted,
                only_deleted,
                ..QueryPlan::new("<CACHEDIR.TAG>")
            };
            let mut states = Vec::new();
            visit_drive_search_index_rows(
                DriveLetter::C,
                temp.path(),
                &plan,
                &[],
                include_deleted,
                only_deleted,
                |row| {
                    states.push(row.has_deleted_entries);
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            let visible = if only_deleted {
                overlay_deleted
            } else {
                include_deleted || !overlay_deleted
            };
            assert_eq!(
                states,
                if visible {
                    vec![overlay_deleted]
                } else {
                    Vec::new()
                },
                "overlay_deleted={overlay_deleted}, include_deleted={include_deleted}, only_deleted={only_deleted}"
            );
        }
    }
    Ok(())
}

#[test]
fn visitor_errors_do_not_claim_an_existing_index_is_missing() -> eyre::Result<()> {
    for has_overlay in [false, true] {
        let temp = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        let rows = [SearchIndexPathRow {
            path: String::from(r"C:\example.jpg").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }];
        for index_path in [&paths.base_index_path, &paths.overlay_index_path]
            .into_iter()
            .take(usize::from(has_overlay) + 1)
        {
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &rows,
            )?
            .write_to_path(index_path)?;
        }

        let error = visit_drive_search_index_rows(
            DriveLetter::C,
            temp.path(),
            &QueryPlan::single_rule(QueryRule::MatchAll),
            &[],
            false,
            false,
            |_| {
                Err(eyre::eyre!(
                    "rules visitor failed: no enclosing git root was found"
                ))
            },
        )
        .expect_err("visitor errors must propagate from valid indexes");
        let report = format!("{error:#}");
        assert!(report.contains("rules visitor failed"), "{report}");
        assert!(!report.contains("Fast query requires"), "{report}");
        assert!(!report.contains("Run `"), "{report}");
    }
    Ok(())
}

#[test]
fn missing_base_index_reports_the_current_sync_command() -> eyre::Result<()> {
    for has_overlay in [false, true] {
        let temp = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        if has_overlay {
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
                &[SearchIndexPathRow {
                    path: String::from(r"C:\example.jpg").into(),
                    has_deleted_entries: false,
                    frn: None,
                    modified_unix_ms: None,
                    size_bytes: None,
                }],
            )?
            .write_to_path(&paths.overlay_index_path)?;
        }

        let error = visit_drive_search_index_rows(
            DriveLetter::C,
            temp.path(),
            &QueryPlan::single_rule(QueryRule::MatchAll),
            &[],
            false,
            false,
            |_| unreachable!("a missing base index must prevent row visitation"),
        )
        .expect_err("a missing base index must fail even when an overlay exists");
        let report = format!("{error:#}");
        assert!(report.contains("Fast query requires"), "{report}");
        assert!(
            report.contains(
                &RecoveryCommand::RebuildSearchIndex(DriveLetterPattern("C".into())).render()?
            ),
            "{report}"
        );
    }
    Ok(())
}

#[test]
fn invalid_existing_indexes_do_not_report_a_missing_index() -> eyre::Result<()> {
    for is_directory in [false, true] {
        let temp = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        if is_directory {
            std::fs::create_dir(&paths.base_index_path)?;
        } else {
            std::fs::write(&paths.base_index_path, b"invalid search index")?;
        }
        let error = visit_drive_search_index_rows(
            DriveLetter::C,
            temp.path(),
            &QueryPlan::single_rule(QueryRule::MatchAll),
            &[],
            false,
            false,
            |_| unreachable!("an invalid index must prevent row visitation"),
        )
        .expect_err("invalid indexes must retain their load failure");
        let report = format!("{error:#}");
        assert!(!report.contains("Fast query requires"), "{report}");
        assert!(!report.contains("Run `"), "{report}");
    }
    Ok(())
}

fn parse_index(rows: &[SearchIndexPathRow]) -> eyre::Result<ParsedSearchIndex<'static>> {
    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        rows,
    )?
    .into_inner()?;
    let bytes = Box::leak(bytes.into_boxed_slice());
    SearchIndexBytes::new(bytes).parse_trusted_for_query()
}

#[cfg(windows)]
#[test]
fn scope_prefilter_excludes_out_of_scope_match_all_rows() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let scope_dir = temp_dir.path().join("alpha").join("beta").join("gamma");
    let in_scope_file = scope_dir.join("match-one.txt");
    let nested_in_scope_file = scope_dir.join("nested").join("match-two.txt");
    let out_of_scope_same_components = temp_dir
        .path()
        .join("alpha")
        .join("other")
        .join("gamma")
        .join("beta")
        .join("mismatch.txt");

    std::fs::create_dir_all(
        in_scope_file
            .parent()
            .expect("in-scope file should have parent"),
    )?;
    std::fs::create_dir_all(
        nested_in_scope_file
            .parent()
            .expect("nested in-scope file should have parent"),
    )?;
    std::fs::create_dir_all(
        out_of_scope_same_components
            .parent()
            .expect("out-of-scope file should have parent"),
    )?;
    std::fs::write(&in_scope_file, [])?;
    std::fs::write(&nested_in_scope_file, [])?;
    std::fs::write(&out_of_scope_same_components, [])?;

    let in_scope_file = dunce::canonicalize(in_scope_file)?;
    let nested_in_scope_file = dunce::canonicalize(nested_in_scope_file)?;
    let out_of_scope_same_components = dunce::canonicalize(out_of_scope_same_components)?;

    let parsed = parse_index(&[
        SearchIndexPathRow {
            path: in_scope_file.to_string_lossy().to_string().into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: out_of_scope_same_components
                .to_string_lossy()
                .to_string()
                .into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: nested_in_scope_file.to_string_lossy().to_string().into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ])?;

    let mut plan = QueryPlan::parse_inputs(&[String::from("<>")])?;
    plan.r#in = vec![scope_dir.to_string_lossy().to_string()];
    let scopes = resolve_query_scopes(&plan.r#in)?;

    let mut matching_rows = Vec::new();
    let control_flow =
        visit_matching_row_indices(&parsed, &plan, scopes.as_slice(), |row_index| {
            matching_rows.push(row_index);
            Ok(ControlFlow::Continue(()))
        })?;

    assert_eq!(control_flow, ControlFlow::Continue(()));
    assert_eq!(matching_rows, vec![0, 2]);

    Ok(())
}

#[cfg(windows)]
#[test]
fn multiple_scopes_union_prefilter_matches() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let alpha_dir = temp_dir.path().join("alpha");
    let beta_dir = temp_dir.path().join("beta");
    let alpha_file = alpha_dir.join("match-one.txt");
    let beta_file = beta_dir.join("match-two.txt");
    let out_of_scope_file = temp_dir.path().join("gamma").join("miss.txt");

    std::fs::create_dir_all(alpha_file.parent().expect("alpha file should have parent"))?;
    std::fs::create_dir_all(beta_file.parent().expect("beta file should have parent"))?;
    std::fs::create_dir_all(
        out_of_scope_file
            .parent()
            .expect("out-of-scope file should have parent"),
    )?;
    std::fs::write(&alpha_file, [])?;
    std::fs::write(&beta_file, [])?;
    std::fs::write(&out_of_scope_file, [])?;

    let alpha_file = dunce::canonicalize(alpha_file)?;
    let beta_file = dunce::canonicalize(beta_file)?;
    let out_of_scope_file = dunce::canonicalize(out_of_scope_file)?;

    let parsed = parse_index(&[
        SearchIndexPathRow {
            path: alpha_file.to_string_lossy().to_string().into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: out_of_scope_file.to_string_lossy().to_string().into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: beta_file.to_string_lossy().to_string().into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ])?;

    let mut plan = QueryPlan::parse_inputs(&[String::from("<>")])?;
    plan.r#in = vec![
        alpha_dir.to_string_lossy().to_string(),
        beta_dir.to_string_lossy().to_string(),
    ];
    let scopes = resolve_query_scopes(&plan.r#in)?;

    let mut matching_rows = Vec::new();
    let control_flow =
        visit_matching_row_indices(&parsed, &plan, scopes.as_slice(), |row_index| {
            matching_rows.push(row_index);
            Ok(ControlFlow::Continue(()))
        })?;

    assert_eq!(control_flow, ControlFlow::Continue(()));
    assert_eq!(matching_rows, vec![0, 2]);

    Ok(())
}
