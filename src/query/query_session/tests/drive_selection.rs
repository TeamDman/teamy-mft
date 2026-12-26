use super::*;

#[test]
fn wildcard_query_warns_for_missing_drive_and_returns_indexed_rows() -> eyre::Result<()> {
    use tracing_subscriber::layer::SubscriberExt;
    let temp = tempfile::tempdir()?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: r"C:\Repos\Cargo.toml".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;
    let warnings = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscriber =
        tracing_subscriber::registry().with(QueryWarningCounter(std::sync::Arc::clone(&warnings)));
    let rows = tracing::subscriber::with_default(subscriber, || {
        collect_selected_fixture_paths(
            &temp,
            &QueryPlan::new("Cargo.toml"),
            vec![DriveLetter::L, DriveLetter::C],
        )
    })?;
    assert_eq!(rows, [r"C:\Repos\Cargo.toml"]);
    assert_eq!(warnings.load(std::sync::atomic::Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn explicit_drives_require_every_selected_index() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: r"C:\Repos\Cargo.toml".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;
    for pattern in ["L", "CL"] {
        let plan = QueryPlan {
            drive_letter_pattern: DriveLetterPattern(pattern.into()),
            ..QueryPlan::new("Cargo.toml")
        };
        let error = collect_selected_fixture_paths(
            &temp,
            &plan,
            plan.drive_letter_pattern.into_drive_letters()?,
        )
        .unwrap_err();
        assert!(error.to_string().contains("Fast query requires"));
    }
    Ok(())
}

#[test]
fn wildcard_query_with_all_indexes_missing_warns_and_returns_no_rows() -> eyre::Result<()> {
    use tracing_subscriber::layer::SubscriberExt;
    let temp = tempfile::tempdir()?;
    let warnings = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscriber =
        tracing_subscriber::registry().with(QueryWarningCounter(std::sync::Arc::clone(&warnings)));
    let rows = tracing::subscriber::with_default(subscriber, || {
        collect_selected_fixture_paths(
            &temp,
            &QueryPlan::new("Cargo.toml"),
            vec![DriveLetter::L, DriveLetter::M],
        )
    })?;
    assert_eq!(rows, Vec::<String>::new());
    assert_eq!(warnings.load(std::sync::atomic::Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn scoped_wildcard_query_keeps_missing_index_error() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let plan = QueryPlan {
        r#in: vec![temp.path().to_string_lossy().into_owned()],
        ..QueryPlan::new("Cargo.toml")
    };
    let drives = plan
        .drive_letter_pattern
        .into_drive_letters_for_scope_roots([temp.path()])?;
    let error = collect_selected_fixture_paths(&temp, &plan, drives).unwrap_err();
    assert!(error.to_string().contains("Fast query requires"));
    Ok(())
}

#[test]
fn wildcard_query_does_not_skip_corrupt_or_nonfile_indexes() -> eyre::Result<()> {
    for directory in [false, true] {
        let temp = tempfile::tempdir()?;
        let path = DriveArtifactInfo::new(temp.path(), DriveLetter::L).base_index_path;
        if directory {
            std::fs::create_dir(&path)?;
        } else {
            std::fs::write(&path, b"corrupt index")?;
        }
        let error = collect_selected_fixture_paths(
            &temp,
            &QueryPlan::new("Cargo.toml"),
            vec![DriveLetter::L],
        )
        .expect_err("corrupt indexes and index directories should fail wildcard queries");
        let report = format!("{error:#}");
        assert!(!report.contains("Fast query requires"), "{report}");
        assert!(!report.contains("Run `"), "{report}");
    }
    Ok(())
}

#[test]
fn wildcard_query_does_not_hide_corrupt_overlay_or_invalid_filter_rule() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: r"C:\Repos\Cargo.toml".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;
    std::fs::write(
        DriveArtifactInfo::new(temp.path(), DriveLetter::C).overlay_index_path,
        b"corrupt overlay",
    )?;
    let _error = collect_selected_fixture_paths(
        &temp,
        &QueryPlan::new("Cargo.toml"),
        vec![DriveLetter::L, DriveLetter::C],
    )
    .expect_err("corrupt overlays should fail wildcard queries");
    let plan = QueryPlan {
        filter_rules: vec![crate::query::QueryFilterRuleLine::parse("INCLUDE [")?],
        ..QueryPlan::new("Cargo.toml")
    };
    let _error = collect_selected_fixture_paths(&temp, &plan, vec![DriveLetter::L])
        .expect_err("invalid explicit filter rules should fail wildcard queries");
    Ok(())
}
