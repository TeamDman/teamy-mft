use super::*;
use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::machine::usn::USN_REASON_RENAME_NEW_NAME;
use crate::machine::usn::USN_REASON_RENAME_OLD_NAME;
use crate::machine::usn::UsnEvent;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileLink;
use uuid::Uuid;

#[test]
fn stateless_base_cannot_accept_manual_path_mutations() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
    SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(0),
        0,
    ))
    .write_to_path(&paths.base_index_path)?;
    let error = PublishedOverlayUpdate::load(&paths).unwrap_err();
    assert!(error.to_string().contains("missing its identity graph"));
    assert!(!paths.overlay_index_path.exists());
    Ok(())
}

#[test]
fn native_reconciliation_requires_persisted_volume_identity_before_reads() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
    SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(1024),
        0,
    ))
    .with_state(IndexState::Base(IndexedDriveSnapshot {
        generation: Uuid::new_v4(),
        journal: None,
        graph: IndexedDriveGraph::from_records(
            DriveLetter::C,
            5,
            [(
                5,
                IndexedFileRecord {
                    is_directory: true,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: Vec::new(),
                },
            )]
            .into_iter()
            .collect(),
        )?,
    }))
    .write_to_path(&paths.base_index_path)?;
    let mut update = PublishedOverlayUpdate::load(&paths)?;
    let target = Path::new(r"C:\new.txt");
    let error = update
        .reconcile_records(target, false, &[], [10].into_iter().collect(), |_| {
            panic!("missing volume identity must prevent native record reads")
        })
        .unwrap_err();
    let expected = "Published index has no volume identity for native path reconciliation; rebuild with a journal-enabled full sync";
    assert_eq!(error.to_string(), expected);
    let error = update
        .reconcile_paths(
            target,
            false,
            &[SearchIndexPathRow {
                path: r"C:\new.txt".into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            }],
        )
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert!(!paths.overlay_index_path.exists());
    assert!(update.delta.records.is_empty());
    assert!(update.rows_by_path.is_empty());
    update.publish(&paths)?;
    let unchanged = PublishedOverlayUpdate::load(&paths)?;
    assert!(unchanged.delta.journal.is_none());
    assert!(unchanged.delta.records.is_empty());
    Ok(())
}

#[test]
fn native_path_identity_matches_hard_links_and_handles_missing_files() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("file.txt");
    let link = temp.path().join("linked.txt");
    std::fs::write(&file, [])?;
    std::fs::hard_link(&file, &link)?;
    let identity = PublishedOverlayUpdate::current_file_reference(&file, None)?;
    assert!(identity.is_some());
    assert_eq!(
        PublishedOverlayUpdate::current_file_reference(&link, None)?,
        identity
    );
    assert_eq!(
        PublishedOverlayUpdate::current_file_reference(&temp.path().join("missing.txt"), None)?,
        None
    );
    Ok(())
}

fn publish_base_graph(
    directory: &Path,
    records: FxHashMap<u64, IndexedFileRecord>,
) -> eyre::Result<DriveArtifactInfo> {
    let graph = IndexedDriveGraph::from_records(DriveLetter::C, 5, records)?;
    let paths = DriveArtifactInfo::new(directory, DriveLetter::C);
    CancellationToken::new().with_scope(|cancel| {
        let rows = graph.project_rows(&cancel)?;
        SearchIndexBytesMut::from_owned_rows(
            SearchIndexHeader::new(
                DriveLetter::C,
                Information::new::<byte>(1024),
                u64::try_from(rows.len())?,
            ),
            rows,
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation: Uuid::new_v4(),
            journal: Some(IndexedJournalCursor {
                volume_serial_number: 42,
                journal_id: 7,
                next_usn: 100,
            }),
            graph,
        }))
        .write_to_path(&paths.base_index_path)
    })?;
    Ok(paths)
}

#[test]
fn manually_discovered_subtree_resumes_with_identities_for_later_renames() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = publish_base_graph(
        temp.path(),
        [(
            5,
            IndexedFileRecord {
                is_directory: true,
                modified_unix_ms: None,
                size_bytes: None,
                links: Vec::new(),
            },
        )]
        .into_iter()
        .collect(),
    )?;
    let native = FxHashMap::from_iter([
        (
            10,
            IndexedFileRecord {
                is_directory: true,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: "folder".into(),
                    is_deleted: false,
                }],
            },
        ),
        (
            11,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 10,
                    name: "new.txt".into(),
                    is_deleted: false,
                }],
            },
        ),
    ]);
    let mut update = PublishedOverlayUpdate::load(&paths)?;
    update.reconcile_records(
        Path::new(r"C:\folder"),
        true,
        &[SearchIndexPathRow {
            path: r"C:\folder\new.txt".into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        }],
        [11].into_iter().collect(),
        |frn| Ok(native.get(&frn).cloned()),
    )?;
    assert!(!update.rows_by_path[&Pathlike::from(r"C:\folder\new.txt")].has_deleted_entries);
    update.publish(&paths)?;
    let resumed = PublishedOverlayUpdate::load(&paths)?;
    let mut graph = resumed.graph;
    let delta = resumed.delta;
    assert_eq!(delta.records.len(), 2);
    assert_eq!(
        delta.journal.unwrap().next_usn,
        100,
        "manual corrections must not skip unprocessed journal history"
    );
    for (usn, reason, name) in [
        (110, USN_REASON_RENAME_OLD_NAME, "folder"),
        (120, USN_REASON_RENAME_NEW_NAME, "renamed"),
    ] {
        graph.apply_event(&UsnEvent {
            frn: 10,
            parent_frn: 5,
            usn,
            reason,
            file_attributes: 0x10,
            timestamp_unix_ms: None,
            name: name.into(),
        })?;
    }
    assert_eq!(graph.path_state(&r"C:\folder\new.txt".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\renamed\new.txt".into()), Some(true));
    Ok(())
}

#[test]
fn manual_link_removal_preserves_other_native_links_and_saved_cursor() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = publish_base_graph(
        temp.path(),
        [
            (
                5,
                IndexedFileRecord {
                    is_directory: true,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: Vec::new(),
                },
            ),
            (
                10,
                IndexedFileRecord {
                    is_directory: false,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![
                        IndexedFileLink {
                            parent_frn: 5,
                            name: "removed.txt".into(),
                            is_deleted: false,
                        },
                        IndexedFileLink {
                            parent_frn: 5,
                            name: "kept.txt".into(),
                            is_deleted: false,
                        },
                    ],
                },
            ),
        ]
        .into_iter()
        .collect(),
    )?;
    let current = IndexedFileRecord {
        is_directory: false,
        modified_unix_ms: None,
        size_bytes: None,
        links: vec![IndexedFileLink {
            parent_frn: 5,
            name: "kept.txt".into(),
            is_deleted: false,
        }],
    };
    let mut update = PublishedOverlayUpdate::load(&paths)?;
    update.reconcile_records(
        Path::new(r"C:\removed.txt"),
        false,
        &[],
        FxHashSet::default(),
        |frn| {
            assert_eq!(frn, 10);
            Ok(Some(current.clone()))
        },
    )?;
    assert!(update.rows_by_path[&Pathlike::from(r"C:\removed.txt")].has_deleted_entries);
    assert!(!update.rows_by_path[&Pathlike::from(r"C:\kept.txt")].has_deleted_entries);
    update.publish(&paths)?;
    let resumed = PublishedOverlayUpdate::load(&paths)?;
    let graph = resumed.graph;
    let delta = resumed.delta;
    assert_eq!(graph.path_state(&r"C:\removed.txt".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\kept.txt".into()), Some(true));
    assert_eq!(delta.journal.unwrap().next_usn, 100);
    Ok(())
}
