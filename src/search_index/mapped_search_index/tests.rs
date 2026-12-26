use super::MappedSearchIndex;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileRecord;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_MAGIC;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use rustc_hash::FxHashMap;
use std::fs;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

#[test]
fn replacing_index_preserves_readers_of_previous_mapping() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("C.mft_search_index");
    let header = SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1);
    let old_rows = vec![SearchIndexPathRow {
        path: String::from("C:\\before.txt").into(),
        has_deleted_entries: false,
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    }];
    let new_rows = vec![SearchIndexPathRow {
        path: String::from("C:\\after.txt").into(),
        has_deleted_entries: false,
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    }];
    SearchIndexBytesMut::from_rows(header, &old_rows)?.write_to_path(&path)?;
    let previous = MappedSearchIndex::open(&path)?;
    SearchIndexBytesMut::from_rows(header, &new_rows)?.write_to_path(&path)?;
    let current = MappedSearchIndex::open(&path)?;
    assert_eq!(previous.rows()?, old_rows);
    assert_eq!(current.rows()?, new_rows);
    Ok(())
}

#[test]
fn matching_overlay_validates_identity_and_keeps_cursor_only_state() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
    let generation = Uuid::from_u128(11);
    let base_state = IndexState::Base(IndexedDriveSnapshot {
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
    });
    let rows = vec![SearchIndexPathRow {
        path: String::from("C:\\file.txt").into(),
        has_deleted_entries: false,
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    }];
    SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1),
        &rows,
    )?
    .with_state(base_state)
    .write_to_path(&paths.base_index_path)?;
    let base = MappedSearchIndex::open(&paths.base_index_path)?;
    assert!(base.matching_overlay(&paths)?.is_none());

    let overlay_state = IndexState::Overlay(IndexedDriveDelta {
        base_generation: generation,
        journal: None,
        records: FxHashMap::default(),
    });
    for (drive, overlay_rows, expected) in [
        (DriveLetter::C, rows.as_slice(), true),
        (DriveLetter::D, rows.as_slice(), false),
        (DriveLetter::C, &[][..], true),
    ] {
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(
                drive,
                Information::new::<byte>(0),
                u64::try_from(overlay_rows.len())?,
            ),
            overlay_rows,
        )?
        .with_state(overlay_state.clone())
        .write_to_path(&paths.overlay_index_path)?;
        assert_eq!(base.matching_overlay(&paths)?.is_some(), expected);
    }
    let mut invalid = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1),
        &rows,
    )?
    .with_state(overlay_state)
    .into_inner()?;
    invalid[crate::search_index::format::SEARCH_INDEX_HEADER_LEN + 8] = 3;
    fs::write(&paths.overlay_index_path, invalid)?;
    let _error = base.matching_overlay(&paths).unwrap_err();
    // A new base can be committed before an old-format overlay is reset.
    let mut obsolete = SEARCH_INDEX_MAGIC.to_vec();
    obsolete.extend_from_slice(&7_u16.to_le_bytes());
    fs::write(&paths.overlay_index_path, obsolete)?;
    assert!(base.matching_overlay(&paths)?.is_none());
    Ok(())
}

#[test]
fn row_views_reads_paths_without_materializing_all_rows() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let index_path = temp_dir.path().join("C.mft_search_index");
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\alpha.txt").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\beta.LOG").into(),
            has_deleted_entries: true,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .write_to_path(&index_path)?;

    let mapped = MappedSearchIndex::open(&index_path)?;
    let views = mapped.row_views()?.collect::<eyre::Result<Vec<_>>>()?;

    assert_eq!(views.len(), 2);
    assert_eq!(views[0].path().as_str(), "C:\\alpha.txt");
    assert_eq!(
        views[0]
            .segment_views()
            .map(|segment| segment.normalized)
            .collect::<Vec<_>>(),
        vec!["alpha.txt", "c:"]
    );
    assert!(!views[0].has_deleted_entries);
    assert_eq!(views[1].path().as_str(), "C:\\beta.LOG");
    assert_eq!(
        views[1]
            .segment_views()
            .map(|segment| segment.normalized)
            .collect::<Vec<_>>(),
        vec!["beta.log", "c:"]
    );
    assert!(views[1].has_deleted_entries);

    let bytes = mapped.bytes();
    let bytes_start = bytes.as_ptr() as usize;
    let bytes_end = bytes_start + bytes.len();
    let first_segment = views[0]
        .segment_views()
        .next()
        .expect("row should contain at least one path segment");
    let first_ptr = first_segment.display_bytes().as_ptr() as usize;
    assert!((bytes_start..bytes_end).contains(&first_ptr));

    Ok(())
}

#[test]
fn opening_legacy_v1_indexes_prompts_a_sync_rebuild() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let index_path = temp_dir.path().join("C.mft_search_index");

    let mut bytes = Vec::new();
    bytes.extend_from_slice(SEARCH_INDEX_MAGIC);
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.push(b'C');
    bytes.extend_from_slice(&123u64.to_le_bytes());
    bytes.extend_from_slice(&1u64.to_le_bytes());

    let path = b"C:\\legacy.txt";
    bytes.extend_from_slice(&u32::try_from(path.len())?.to_le_bytes());
    bytes.push(0);
    bytes.extend_from_slice(path);

    assert_ne!(bytes, Vec::new());
    fs::write(&index_path, bytes)?;

    let error = MappedSearchIndex::open(&index_path).expect_err("legacy index should be rejected");
    let message = error.to_string();

    assert!(message.contains("Unsupported search index version 1"));
    assert!(message.contains(" sync "));
    assert!(message.contains("--drive-letter-pattern C"));
    assert!(message.contains("--if-exists overwrite"));

    Ok(())
}

#[test]
fn lookup_frn_and_subtree_max_modified_on_mapped_index() -> eyre::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let index_path = temp_dir.path().join("C.mft_search_index");
    let shared_frn = (3_u64 << 48) | 0x0042;
    let rows = vec![
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo\src\lib.rs").into(),
            has_deleted_entries: false,
            frn: Some(shared_frn),
            modified_unix_ms: Some(1_700_000_500_000),
            size_bytes: Some(256),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo\src\hardlink.rs").into(),
            has_deleted_entries: false,
            frn: Some(shared_frn),
            modified_unix_ms: Some(1_700_000_500_000),
            size_bytes: Some(256),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo\.git\index").into(),
            has_deleted_entries: false,
            frn: Some(100),
            modified_unix_ms: Some(1_900_000_000_000),
            size_bytes: Some(4096),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo\target\debug\app.exe").into(),
            has_deleted_entries: false,
            frn: Some(101),
            modified_unix_ms: Some(1_950_000_000_000),
            size_bytes: Some(1_000_000),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo\deleted_new.rs").into(),
            has_deleted_entries: true,
            frn: Some(102),
            modified_unix_ms: Some(2_000_000_000_000),
            size_bytes: Some(10),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\target\repo2\newer.rs").into(),
            has_deleted_entries: false,
            frn: Some(103),
            modified_unix_ms: Some(2_100_000_000_000),
            size_bytes: Some(20),
        },
    ];
    SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(1024),
            u64::try_from(rows.len())?,
        ),
        &rows,
    )?
    .write_to_path(&index_path)?;

    let mapped = MappedSearchIndex::open(&index_path)?;
    let frn_hits = mapped.lookup_frn(shared_frn)?;
    assert_eq!(frn_hits.len(), 2);
    assert_eq!(frn_hits[0].path.as_str(), r"C:\target\repo\src\lib.rs");
    assert_eq!(frn_hits[1].path.as_str(), r"C:\target\repo\src\hardlink.rs");
    assert_eq!(frn_hits[0].size_bytes, Some(256));
    assert_eq!(mapped.lookup_frn(999_999)?, Vec::new());

    // Prefix itself contains "target", which must NOT exclude descendants under C:\target\repo,
    // while relative `.git` and `target` segments, deleted files, and sibling `repo2` ARE excluded.
    assert_eq!(
        mapped.subtree_max_modified_unix_ms(r"C:\target\repo", &[".git", "target"])?,
        Some(1_700_000_500_000)
    );
    // Without exclusions, `target\debug\app.exe` wins (still ignoring deleted & sibling repo2).
    assert_eq!(
        mapped.subtree_max_modified_unix_ms(r"C:\target\repo", &[])?,
        Some(1_950_000_000_000)
    );
    assert_eq!(
        mapped.subtree_max_modified_unix_ms(r"C:\nonexistent", &[".git"])?,
        None
    );
    Ok(())
}
