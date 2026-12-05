use super::*;

#[test]
fn wildcard_query_ignores_inactive_orphaned_git_root_rules() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let review_config = temp.path().join("staged-review").join(".config");
    std::fs::create_dir_all(&review_config)?;
    let rule_path = review_config.join("sample.teamy-mft.teamy_mft_rules");
    std::fs::write(
        &rule_path,
        "DEFAULT RULE IS EXCLUDE\n\nORDER 2 INCLUDE {GIT_ROOT}\n",
    )?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: rule_path.to_string_lossy().into_owned().into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: r"C:\Photos\20181226_145513.jpg".into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: r"C:\Recipes\hotsauce.txt".into(),
                has_deleted_entries: false,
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
fn wildcard_query_ignores_inactive_profile_syntax_errors() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let rule_path = temp.path().join("broken.teamy-mft.teamy_mft_rules");
    std::fs::write(&rule_path, "THIS IS NOT A RULE\n")?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: rule_path.to_string_lossy().into_owned().into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: r"C:\Recipes\hotsauce.txt".into(),
                has_deleted_entries: false,
            },
        ],
    )?;
    let rows =
        collect_selected_fixture_paths(&temp, &QueryPlan::new("hotsauce"), vec![DriveLetter::C])?;
    assert_eq!(rows, [r"C:\Recipes\hotsauce.txt"]);
    Ok(())
}

#[test]
fn wildcard_query_ignores_inactive_profile_invalid_utf8() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let rule_path = temp.path().join("broken.teamy-mft.teamy_mft_rules");
    std::fs::write(&rule_path, [0xff, 0xfe])?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: rule_path.to_string_lossy().into_owned().into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: r"C:\Recipes\hotsauce.txt".into(),
                has_deleted_entries: false,
            },
        ],
    )?;
    let rows =
        collect_selected_fixture_paths(&temp, &QueryPlan::new("hotsauce"), vec![DriveLetter::C])?;
    assert_eq!(rows, [r"C:\Recipes\hotsauce.txt"]);
    Ok(())
}

#[test]
fn selected_orphaned_git_root_rules_keep_their_error() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let rule_path = temp.path().join("sample.teamy-mft.teamy_mft_rules");
    std::fs::write(
        &rule_path,
        "DEFAULT RULE IS EXCLUDE\n\nORDER 2 INCLUDE {GIT_ROOT}\n",
    )?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: rule_path.to_string_lossy().into_owned().into(),
            has_deleted_entries: false,
        }],
    )?;
    let plan = QueryPlan {
        profile: Some("teamy-mft".into()),
        ..QueryPlan::new("20181226_145513.jpg")
    };
    let error = collect_selected_fixture_paths(&temp, &plan, vec![DriveLetter::C])
        .expect_err("selected invalid rules must still fail the query");
    let report = format!("{error:#}");
    assert!(report.contains("uses {GIT_ROOT} but no enclosing git root was found"));
    assert!(report.contains("sample.teamy-mft.teamy_mft_rules:3"));
    assert!(!report.contains("Fast query requires"), "{report}");
    assert!(!report.contains("Run `"), "{report}");
    Ok(())
}

#[test]
fn global_orphaned_git_root_rules_keep_their_error() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let rule_path = temp.path().join("sample.teamy_mft_rules");
    std::fs::write(&rule_path, "INCLUDE {GIT_ROOT}\n")?;
    write_drive_index(
        &temp,
        DriveLetter::C,
        &[SearchIndexPathRow {
            path: rule_path.to_string_lossy().into_owned().into(),
            has_deleted_entries: false,
        }],
    )?;
    let error =
        collect_selected_fixture_paths(&temp, &QueryPlan::new("hotsauce"), vec![DriveLetter::C])
            .expect_err("invalid global rules must still fail the default query");
    let report = format!("{error:#}");
    assert!(report.contains("uses {GIT_ROOT} but no enclosing git root was found"));
    assert!(report.contains("sample.teamy_mft_rules:1"));
    assert!(!report.contains("Fast query requires"), "{report}");
    assert!(!report.contains("Run `"), "{report}");
    Ok(())
}
