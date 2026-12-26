use super::DriveArtifactInfo;
use super::LiveDriveState;
use super::OVERLAY_SEARCH_INDEX_TEMP_FILE_EXTENSION;
use super::current_unix_ms;
use super::save_checkpoint;
use crate::cancellation::CancellationToken;
use crate::daemon::MachineErrorKind;
use crate::domain::DriveLetter;
use crate::machine::config::PublishedCheckpoint;
use crate::machine::usn::JournalCursor;
use crate::machine::usn::USN_REASON_FILE_CREATE;
use crate::machine::usn::USN_REASON_FILE_DELETE;
use crate::machine::usn::USN_REASON_HARD_LINK_CHANGE;
use crate::machine::usn::USN_REASON_RENAME_NEW_NAME;
use crate::machine::usn::USN_REASON_RENAME_OLD_NAME;
use crate::machine::usn::UsnEvent;
use crate::machine::usn::UsnReadBatch;
use crate::query::QueryLimit;
use crate::query::QueryPlan;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileLink;
use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::PublishedDriveIndexes;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::sync::IfExistsOutputBehaviour;
use crate::sync::SyncRequest;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use teamy_cancellation::CancellationScope;
use tokio::runtime::Builder;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

fn resume_published(
    sync_dir: &Path,
    paths: DriveArtifactInfo,
    cancel: &CancellationScope,
) -> eyre::Result<LiveDriveState> {
    let indexes = PublishedDriveIndexes::open(paths, cancel)?;
    LiveDriveState::resume_from_indexes(sync_dir, indexes, cancel)
}

fn base_graph() -> IndexedDriveGraph {
    let mut nodes = FxHashMap::default();
    nodes.insert(
        5,
        IndexedFileRecord {
            is_directory: true,
            modified_unix_ms: None,
            size_bytes: None,
            links: Vec::new(),
        },
    );
    nodes.insert(
        10,
        IndexedFileRecord {
            is_directory: false,
            modified_unix_ms: None,
            size_bytes: None,
            links: vec![IndexedFileLink {
                parent_frn: 5,
                name: String::from("alpha.txt"),
                is_deleted: false,
            }],
        },
    );
    IndexedDriveGraph::from_records(DriveLetter::C, 5, nodes).unwrap()
}

fn state_from_graph(
    cache_dir: &Path,
    drive_letter: DriveLetter,
    mut graph: IndexedDriveGraph,
    rule_file_paths: &[&Path],
) -> LiveDriveState {
    CancellationToken::new()
        .with_scope(|scope| {
            graph.drive_letter = drive_letter;
            let paths = DriveArtifactInfo::new(cache_dir, drive_letter);
            let mut rows = graph.project_rows(&scope)?;
            rows.extend(rule_file_paths.iter().map(|path| SearchIndexPathRow {
                path: path.display().to_string().into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            }));
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(
                    drive_letter,
                    Information::new::<byte>(123),
                    u64::try_from(rows.len())?,
                ),
                &rows,
            )?
            .with_state(IndexState::Base(IndexedDriveSnapshot {
                generation: Uuid::from_u128(1),
                journal: Some(IndexedJournalCursor {
                    volume_serial_number: 77,
                    journal_id: 5,
                    next_usn: 100,
                }),
                graph,
            }))
            .write_to_path(&paths.base_index_path)?;
            resume_published(cache_dir, paths, &scope)
        })
        .unwrap()
}

#[cfg(windows)]
fn drive_letter_from_path(path: &Path) -> DriveLetter {
    let Some(std::path::Component::Prefix(prefix)) = path.components().next() else {
        panic!("windows test path should have a drive prefix");
    };
    let (std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive)) = prefix.kind()
    else {
        panic!("windows test path should have a drive prefix");
    };
    DriveLetter::try_from(drive).expect("windows test path should have a valid drive letter")
}

#[cfg(windows)]
fn windows_components_below_root(path: &Path) -> Vec<String> {
    use std::path::Component;

    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
            Component::Prefix(_) | Component::RootDir => None,
            Component::CurDir | Component::ParentDir => {
                panic!("canonical windows test path should not contain relative components")
            }
        })
        .collect()
}

#[cfg(windows)]
fn graph_from_file_paths(paths: &[&Path]) -> IndexedDriveGraph {
    let drive_letter = drive_letter_from_path(
        paths
            .first()
            .copied()
            .expect("graph should include at least one path"),
    );
    let mut nodes = FxHashMap::default();
    nodes.insert(
        5,
        IndexedFileRecord {
            is_directory: true,
            modified_unix_ms: None,
            size_bytes: None,
            links: Vec::new(),
        },
    );
    let mut directory_frns = FxHashMap::<Vec<String>, u64>::default();
    directory_frns.insert(Vec::new(), 5);
    let mut file_frns = FxHashMap::<Vec<String>, u64>::default();
    let mut next_frn = 6u64;

    for path in paths {
        let components = windows_components_below_root(path);
        assert!(
            !components.is_empty(),
            "graph file path should contain at least one component below the drive root"
        );

        let mut prefix = Vec::<String>::new();
        let mut parent_frn = 5u64;
        for directory_name in &components[..components.len() - 1] {
            prefix.push(directory_name.clone());
            if let Some(existing_frn) = directory_frns.get(&prefix).copied() {
                parent_frn = existing_frn;
                continue;
            }

            let frn = next_frn;
            next_frn += 1;
            nodes.insert(
                frn,
                IndexedFileRecord {
                    is_directory: true,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![IndexedFileLink {
                        parent_frn,
                        name: directory_name.clone(),
                        is_deleted: false,
                    }],
                },
            );
            directory_frns.insert(prefix.clone(), frn);
            parent_frn = frn;
        }

        if file_frns.contains_key(&components) {
            continue;
        }

        let frn = next_frn;
        next_frn += 1;
        nodes.insert(
            frn,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn,
                    name: components
                        .last()
                        .expect("file path should have a leaf component")
                        .clone(),
                    is_deleted: false,
                }],
            },
        );
        file_frns.insert(components, frn);
    }

    IndexedDriveGraph::from_records(drive_letter, 5, nodes).unwrap()
}

fn event(
    frn: u64,
    parent_frn: u64,
    usn: u64,
    name: &str,
    reason: u32,
    directory: bool,
) -> UsnEvent {
    UsnEvent {
        frn,
        parent_frn,
        usn,
        reason,
        file_attributes: if directory { 0x10 } else { 0 },
        timestamp_unix_ms: None,
        name: name.into(),
    }
}

mod journal_replay;
mod native_refresh;
mod publication;
mod query;
