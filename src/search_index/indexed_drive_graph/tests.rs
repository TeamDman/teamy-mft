use super::*;
use crate::cancellation::CancellationToken;

fn fixture() -> IndexedDriveGraph {
    IndexedDriveGraph::from_records(
        DriveLetter::C,
        5,
        FxHashMap::from_iter([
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
                    is_directory: true,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![IndexedFileLink {
                        parent_frn: 5,
                        name: "docs".into(),
                        is_deleted: false,
                    }],
                },
            ),
            (
                20,
                IndexedFileRecord {
                    is_directory: false,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![IndexedFileLink {
                        parent_frn: 10,
                        name: "report.txt".into(),
                        is_deleted: false,
                    }],
                },
            ),
            (
                30,
                IndexedFileRecord {
                    is_directory: false,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![IndexedFileLink {
                        parent_frn: 5,
                        name: "unrelated.txt".into(),
                        is_deleted: false,
                    }],
                },
            ),
        ]),
    )
    .expect("valid graph fixture")
}

fn topology_event(frn: u64, parent_frn: u64, name: &str, reason: u32, directory: bool) -> UsnEvent {
    UsnEvent {
        frn,
        parent_frn,
        usn: 1,
        reason,
        file_attributes: if directory { 0x10 } else { 0 },
        timestamp_unix_ms: None,
        name: name.into(),
    }
}

#[test]
fn directory_rename_updates_only_affected_paths_and_matches_full_projection() {
    CancellationToken::new()
        .with_scope(|scope| {
            let mut graph = fixture();
            let before_graph = graph.clone();
            let before = before_graph.projected_rows(&scope).unwrap();
            let mut affected = graph.affected_frns([10]);
            graph
                .apply_event(&topology_event(
                    10,
                    5,
                    "docs",
                    USN_REASON_RENAME_OLD_NAME,
                    true,
                ))
                .unwrap();
            graph
                .apply_event(&topology_event(
                    10,
                    5,
                    "archive",
                    USN_REASON_RENAME_NEW_NAME,
                    true,
                ))
                .unwrap();
            affected.extend(graph.affected_frns([10]));
            assert_eq!(affected, FxHashSet::from_iter([10, 20]));
            let after = graph.projected_rows(&scope).unwrap();
            let mut incremental = before
                .into_iter()
                .map(|row| (row.path, row.is_live))
                .collect::<BTreeMap<_, _>>();
            let mut memo = FxHashMap::default();
            let mut visiting = FxHashSet::default();
            for frn in &affected {
                for old in before_graph.projected_paths_for(*frn, &mut memo, &mut visiting) {
                    incremental.remove(&old.path);
                }
            }
            memo.clear();
            for frn in affected {
                for current in graph.projected_paths_for(frn, &mut memo, &mut visiting) {
                    incremental
                        .entry(current.path)
                        .and_modify(|live| *live |= current.is_live)
                        .or_insert(current.is_live);
                }
            }
            assert_eq!(
                incremental,
                after
                    .into_iter()
                    .map(|row| (row.path, row.is_live))
                    .collect()
            );
            assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
            assert_eq!(
                graph.path_state(&r"C:\archive\report.txt".into()),
                Some(true)
            );
            assert_eq!(graph.path_state(&r"C:\unrelated.txt".into()), Some(true));
            eyre::Ok(())
        })
        .unwrap();
}

#[test]
fn deleting_directory_marks_descendant_paths_deleted() {
    let mut graph = fixture();
    graph
        .apply_event(&topology_event(10, 5, "docs", USN_REASON_FILE_DELETE, true))
        .unwrap();
    assert_eq!(graph.path_state(&r"C:\docs".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
    assert_eq!(graph.affected_frns([10]), FxHashSet::from_iter([10, 20]));
}

#[test]
fn reused_record_number_does_not_reattach_stale_descendants() {
    let mut graph = fixture();
    graph
        .apply_event(&topology_event(10, 5, "docs", USN_REASON_FILE_DELETE, true))
        .unwrap();
    let new_frn = (2_u64 << 48) | 0x000a;
    graph
        .apply_event(&topology_event(
            new_frn,
            5,
            "docs",
            USN_REASON_FILE_CREATE,
            true,
        ))
        .unwrap();
    assert_eq!(
        graph.affected_frns([new_frn]),
        FxHashSet::from_iter([new_frn])
    );
    assert_eq!(graph.path_state(&r"C:\docs".into()), Some(true));
    assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
}

#[test]
fn deleting_old_identity_does_not_hide_new_live_owner_of_same_path() {
    let mut graph = fixture();
    let new_frn = (1_u64 << 48) | 0x001e;
    graph
        .apply_event(&topology_event(
            new_frn,
            5,
            "unrelated.txt",
            USN_REASON_FILE_CREATE,
            false,
        ))
        .unwrap();
    graph
        .apply_event(&topology_event(
            30,
            5,
            "unrelated.txt",
            USN_REASON_FILE_DELETE,
            false,
        ))
        .unwrap();
    assert_eq!(graph.path_state(&r"C:\unrelated.txt".into()), Some(true));
    assert_eq!(graph.path_state(&r"C:\absent.txt".into()), None);
    assert_eq!(graph.path_state(&r"D:\unrelated.txt".into()), None);
    assert_eq!(graph.path_state(&r"C:\".into()), Some(true));
}

#[test]
fn hard_link_reconciliation_preserves_deleted_name_and_other_live_names() {
    let mut graph = fixture();
    graph
        .reconcile_record(
            20,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![
                    IndexedFileLink {
                        parent_frn: 10,
                        name: "second.txt".into(),
                        is_deleted: false,
                    },
                    IndexedFileLink {
                        parent_frn: 5,
                        name: "third.txt".into(),
                        is_deleted: false,
                    },
                ],
            },
        )
        .unwrap();
    assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\docs\second.txt".into()), Some(true));
    assert_eq!(graph.path_state(&r"C:\third.txt".into()), Some(true));
    assert!(graph.affected_frns([10]).contains(&20));
    let before = graph.clone();
    let error = graph
        .apply_event(&topology_event(
            20,
            5,
            "third.txt",
            USN_REASON_HARD_LINK_CHANGE | USN_REASON_FILE_DELETE,
            false,
        ))
        .unwrap_err();
    assert!(error.to_string().contains("requires record reconciliation"));
    assert_eq!(graph, before);
}

#[test]
fn final_file_delete_marks_every_hard_link_deleted() {
    let mut graph = fixture();
    graph
        .apply_event(&topology_event(
            20,
            5,
            "extra.txt",
            USN_REASON_FILE_CREATE,
            false,
        ))
        .unwrap();
    graph
        .apply_event(&topology_event(
            20,
            10,
            "report.txt",
            USN_REASON_FILE_DELETE,
            false,
        ))
        .unwrap();
    assert_eq!(graph.path_state(&r"C:\extra.txt".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
}

#[test]
fn invalid_record_reconciliation_leaves_graph_unchanged() {
    let mut graph = fixture();
    let before = graph.clone();
    let error = graph
        .reconcile_record(
            20,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: "bad\\name".into(),
                    is_deleted: false,
                }],
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("Invalid indexed NTFS file name"));
    assert_eq!(graph, before);
    let error = graph
        .reconcile_record(
            5,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: Vec::new(),
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("root must remain a directory"));
    assert_eq!(graph, before);
}

#[test]
fn missing_parents_and_cycles_do_not_invent_paths() {
    CancellationToken::new()
        .with_scope(|scope| {
            let mut graph = fixture();
            graph
                .reconcile_record(
                    40,
                    IndexedFileRecord {
                        is_directory: true,
                        modified_unix_ms: None,
                        size_bytes: None,
                        links: vec![IndexedFileLink {
                            parent_frn: 41,
                            name: "cycle-a".into(),
                            is_deleted: false,
                        }],
                    },
                )
                .unwrap();
            graph
                .reconcile_record(
                    41,
                    IndexedFileRecord {
                        is_directory: true,
                        modified_unix_ms: None,
                        size_bytes: None,
                        links: vec![IndexedFileLink {
                            parent_frn: 40,
                            name: "cycle-b".into(),
                            is_deleted: false,
                        }],
                    },
                )
                .unwrap();
            graph
                .reconcile_record(
                    50,
                    IndexedFileRecord {
                        is_directory: false,
                        modified_unix_ms: None,
                        size_bytes: None,
                        links: vec![IndexedFileLink {
                            parent_frn: 999,
                            name: "orphan".into(),
                            is_deleted: false,
                        }],
                    },
                )
                .unwrap();
            assert_eq!(
                graph.projected_rows(&scope).unwrap(),
                fixture().projected_rows(&scope).unwrap()
            );
            assert_eq!(graph.affected_frns([40]), FxHashSet::from_iter([40, 41]));
            assert_eq!(graph.affected_frns([999]), FxHashSet::from_iter([999, 50]));
            eyre::Ok(())
        })
        .unwrap();
}

#[test]
fn full_projection_observes_cancellation() {
    let cancellation = CancellationToken::new();
    cancellation
        .with_scope(|scope| {
            scope.clone().request_cancel("cancel graph projection test");
            let error = fixture().projected_rows(&scope).unwrap_err();
            assert!(error.to_string().contains("cancel graph projection test"));
            eyre::Ok(())
        })
        .unwrap();
}

#[test]
fn rollback_restores_exact_graph_and_removes_new_record_edges() {
    let mut graph = fixture();
    let before = graph.clone();
    let previous = FxHashMap::from_iter([(10, graph.records().get(&10).cloned()), (99, None)]);
    graph
        .apply_event(&topology_event(
            10,
            5,
            "archive",
            USN_REASON_RENAME_NEW_NAME,
            true,
        ))
        .unwrap();
    graph
        .apply_event(&topology_event(
            99,
            10,
            "new.txt",
            USN_REASON_FILE_CREATE,
            false,
        ))
        .unwrap();
    graph.restore_records(previous);
    assert_eq!(graph, before);
    assert_eq!(graph.affected_frns([10]), FxHashSet::from_iter([10, 20]));
    assert_eq!(graph.path_state(&r"C:\docs\new.txt".into()), None);
}

#[test]
fn accumulated_rename_flags_keep_final_name_live_until_file_delete() {
    let mut graph = fixture();
    graph
        .apply_event(&topology_event(
            20,
            10,
            "report.txt",
            USN_REASON_RENAME_OLD_NAME,
            false,
        ))
        .unwrap();
    graph
        .apply_event(&topology_event(
            20,
            10,
            "renamed.txt",
            USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME,
            false,
        ))
        .unwrap();
    assert_eq!(graph.path_state(&r"C:\docs\report.txt".into()), Some(false));
    assert_eq!(graph.path_state(&r"C:\docs\renamed.txt".into()), Some(true));
    graph
        .apply_event(&topology_event(
            20,
            10,
            "renamed.txt",
            USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME | USN_REASON_FILE_DELETE,
            false,
        ))
        .unwrap();
    assert_eq!(
        graph.path_state(&r"C:\docs\renamed.txt".into()),
        Some(false)
    );
}

#[test]
fn rollback_of_colliding_name_retains_other_owner_and_parent_memberships() {
    let mut graph = fixture();
    let before = graph.clone();
    graph
        .apply_event(&topology_event(
            99,
            5,
            "unrelated.txt",
            USN_REASON_FILE_CREATE,
            false,
        ))
        .unwrap();
    assert_eq!(graph.records_at_path(&r"C:\unrelated.txt".into()).len(), 2);
    graph.restore_records(FxHashMap::from_iter([(99, None)]));
    assert_eq!(graph, before);
    assert_eq!(
        graph.records_at_path(&r"C:\unrelated.txt".into()),
        FxHashMap::from_iter([(30, true)])
    );
    assert_eq!(
        graph.affected_frns([5]),
        FxHashSet::from_iter([5, 10, 20, 30])
    );
}

#[test]
fn graph_reconstruction_observes_cancellation() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let graph = fixture();
        scope
            .clone()
            .request_cancel("cancel graph reconstruction test");
        let error = IndexedDriveGraph::from_records_with_cancel(
            DriveLetter::C,
            5,
            graph.records().clone(),
            &scope,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cancel graph reconstruction test")
        );
        Ok(())
    })
}
