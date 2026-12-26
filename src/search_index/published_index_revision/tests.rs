use super::PublishedIndexRevision;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileRecord;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::fs::OpenOptions;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

fn write_base(paths: &DriveArtifactInfo, generation: Uuid) -> eyre::Result<()> {
    SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(0),
        0,
    ))
    .with_state(IndexState::Base(IndexedDriveSnapshot {
        generation,
        journal: None,
        graph: IndexedDriveGraph::from_records(
            DriveLetter::C,
            5,
            FxHashMap::from_iter([(
                5,
                IndexedFileRecord {
                    is_directory: true,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![],
                },
            )]),
        )?,
    }))
    .write_to_path(&paths.base_index_path)
}

#[test]
fn revision_tracks_base_generation_and_overlay_appearance() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let paths = DriveArtifactInfo::new(directory.path(), DriveLetter::C);
    write_base(&paths, Uuid::from_u128(1))?;
    let initial = PublishedIndexRevision::load(&paths)?;
    assert_eq!(initial, PublishedIndexRevision::load(&paths)?);
    write_base(&paths, Uuid::from_u128(2))?;
    let rebuilt = PublishedIndexRevision::load(&paths)?;
    assert_ne!(initial, rebuilt);
    SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(0),
        0,
    ))
    .with_state(IndexState::Overlay(IndexedDriveDelta {
        base_generation: Uuid::from_u128(2),
        journal: None,
        records: FxHashMap::default(),
    }))
    .write_to_path(&paths.overlay_index_path)?;
    assert_ne!(rebuilt, PublishedIndexRevision::load(&paths)?);
    Ok(())
}

#[test]
fn replacement_is_detected_even_with_equal_length_and_timestamp() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let paths = DriveArtifactInfo::new(directory.path(), DriveLetter::C);
    let generation = Uuid::from_u128(1);
    write_base(&paths, generation)?;
    for (iteration, name) in ["before.txt", "before.txT"].into_iter().enumerate() {
        let row = SearchIndexPathRow {
            path: format!("C:\\{name}").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        };
        let state = IndexState::Overlay(IndexedDriveDelta {
            base_generation: generation,
            journal: None,
            records: FxHashMap::default(),
        });
        if iteration == 0 {
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1),
                &[row],
            )?
            .with_state(state)
            .write_to_path(&paths.overlay_index_path)?;
        } else {
            let previous = File::open(&paths.overlay_index_path)?;
            let metadata = previous.metadata()?;
            let before = PublishedIndexRevision::load(&paths)?;
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1),
                &[row],
            )?
            .with_state(state)
            .write_to_path(&paths.overlay_index_path)?;
            let current = OpenOptions::new()
                .write(true)
                .open(&paths.overlay_index_path)?;
            current.set_modified(metadata.modified()?)?;
            assert_eq!(current.metadata()?.len(), metadata.len());
            assert_eq!(current.metadata()?.modified()?, metadata.modified()?);
            assert_ne!(before, PublishedIndexRevision::load(&paths)?);
            drop(previous);
        }
    }
    Ok(())
}
