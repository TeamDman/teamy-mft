use super::*;
use crate::query::QueryFilterRuleLine;

#[test]
fn wildcard_query_ignores_stray_rule_files_on_disk() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let bad_rule_path = temp.path().join("broken.teamy_mft_rules");
    std::fs::write(&bad_rule_path, [0xff, 0xfe])?;
    let exclude_all_path = temp.path().join("sample.teamy_mft_rules");
    std::fs::write(&exclude_all_path, "DEFAULT RULE IS EXCLUDE\n")?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: bad_rule_path.to_string_lossy().into_owned().into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: exclude_all_path.to_string_lossy().into_owned().into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: r"C:\Photos\20181226_145513.jpg".into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: r"C:\Recipes\hotsauce.txt".into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ],
    )?;

    for (query, expected) in [
        ("20181226_145513.jpg", r"C:\Photos\20181226_145513.jpg"),
        ("hotsauce", r"C:\Recipes\hotsauce.txt"),
    ] {
        let rows = collect_selected_fixture_paths(
            &temp,
            &QueryPlan::new(query),
            vec![DriveLetter::L, DriveLetter::C],
        )?;
        assert_eq!(rows, [expected]);
    }
    Ok(())
}

#[test]
fn explicit_filter_rules_control_visibility_in_published_session() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: r"C:\Repos\alpha\src\main.rs".into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: r"C:\Repos\alpha\target\debug\main.rs".into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ],
    )?;

    let filter_rules = vec![QueryFilterRuleLine::parse(r"EXCLUDE **\target\**")?];
    let default_rows = collect_selected_fixture_paths(
        &temp,
        &QueryPlan {
            filter_rules: filter_rules.clone(),
            ..QueryPlan::new(".rs>")
        },
        vec![DriveLetter::C],
    )?;
    assert_eq!(default_rows, [r"C:\Repos\alpha\src\main.rs"]);

    let only_filtered_rows = collect_selected_fixture_paths(
        &temp,
        &QueryPlan {
            filter_rules: filter_rules.clone(),
            only_filtered: true,
            ..QueryPlan::new(".rs>")
        },
        vec![DriveLetter::C],
    )?;
    assert_eq!(only_filtered_rows, [r"C:\Repos\alpha\target\debug\main.rs"]);

    let show_filtered_rows = collect_selected_fixture_paths(
        &temp,
        &QueryPlan {
            filter_rules,
            show_filtered: true,
            ..QueryPlan::new(".rs>")
        },
        vec![DriveLetter::C],
    )?;
    assert_eq!(
        show_filtered_rows,
        [
            r"C:\Repos\alpha\src\main.rs",
            r"C:\Repos\alpha\target\debug\main.rs",
        ]
    );
    Ok(())
}

#[test]
fn invalid_explicit_filter_rules_keep_their_error() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: r"C:\Recipes\hotsauce.txt".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
    )?;
    let plan = QueryPlan {
        filter_rules: vec![QueryFilterRuleLine::parse("INCLUDE [")?],
        ..QueryPlan::new("hotsauce")
    };
    let error = collect_selected_fixture_paths(&temp, &plan, vec![DriveLetter::C])
        .expect_err("invalid explicit filter rules must fail the query");
    let report = format!("{error:#}");
    assert!(report.contains("invalid glob pattern"), "{report}");
    assert!(!report.contains("Fast query requires"), "{report}");
    assert!(!report.contains("Run `"), "{report}");
    Ok(())
}
