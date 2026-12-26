use super::*;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "tests all combinations of retained snapshot artifacts and sidecars in one loop"
)]
async fn skipped_snapshots_preserve_sidecars_and_cached_mft() -> eyre::Result<()> {
    CancellationToken::new()
        .with_async_scope(|scope| async move {
            for (mft_exists, index_exists) in [(true, true), (false, true), (true, false)] {
                let temp = tempfile::tempdir()?;
                let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
                let mft = crate::mft::sample_mft_records();
                if mft_exists {
                    std::fs::write(&paths.mft_path, &mft)?;
                }
                if index_exists {
                    std::fs::write(&paths.base_index_path, b"retained base index")?;
                }
                SearchIndexBytesMut::from_rows(
                    SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(1024), 1),
                    &[SearchIndexPathRow {
                        path: String::from(r"C:\added.txt").into(),
                        has_deleted_entries: false,
                        frn: None,
                        modified_unix_ms: None,
                        size_bytes: None,
                    }],
                )?
                .write_to_path(&paths.overlay_index_path)?;
                let checkpoint = PublishedCheckpoint {
                    volume_serial_number: Some(42),
                    journal_id: Some(7),
                    snapshot_usn: Some(100),
                    last_usn: Some(150),
                    overlay_row_count: 1,
                    ..PublishedCheckpoint::empty(
                        DriveLetter::C,
                        crate::search_index::format::SEARCH_INDEX_VERSION,
                    )
                };
                save_checkpoint(&paths.checkpoint_path, &checkpoint)?;
                let overlay_bytes = std::fs::read(&paths.overlay_index_path)?;
                let checkpoint_bytes = std::fs::read(&paths.checkpoint_path)?;
                let request = SyncRequest {
                    sync_dir: temp.path().to_path_buf(),
                    drive_letters: vec![DriveLetter::C],
                    if_exists: IfExistsOutputBehaviour::Skip,
                    parallel: 1.into(),
                    console_pid: None,
                };
                let work = request.prepare()?;
                let expected_decision = if index_exists {
                    SyncDecision::Skip
                } else {
                    SyncDecision::Index
                };
                assert_eq!(work[&DriveLetter::C].1, expected_decision);
                let cursors = FxHashMap::from_iter([(
                    DriveLetter::C,
                    IndexedJournalCursor {
                        volume_serial_number: 42,
                        journal_id: 7,
                        next_usn: 100,
                    },
                )]);
                request.execute_drives(&work, &cursors, &scope).await?;
                assert_eq!(work[&DriveLetter::C].1, expected_decision);
                SyncRequest::publish_sidecars(&work)?;
                if expected_decision == SyncDecision::Skip {
                    assert_eq!(std::fs::read(&paths.overlay_index_path)?, overlay_bytes);
                    assert_eq!(std::fs::read(&paths.checkpoint_path)?, checkpoint_bytes);
                } else {
                    let bytes = std::fs::read(&paths.base_index_path)?;
                    let Some(IndexState::Base(snapshot)) = SearchIndexBytes::new(&bytes).state()?
                    else {
                        panic!("Index build must publish its identity graph");
                    };
                    assert_eq!(snapshot.journal, cursors.get(&DriveLetter::C).copied());
                    let bytes = std::fs::read(&paths.overlay_index_path)?;
                    let Some(IndexState::Overlay(delta)) = SearchIndexBytes::new(&bytes).state()?
                    else {
                        panic!("Index rebuild must initialize a matching overlay");
                    };
                    assert_eq!(delta.base_generation, snapshot.generation);
                    assert_eq!(delta.journal, snapshot.journal);
                    assert!(delta.records.is_empty());
                    let checkpoint = load_checkpoint(&paths.checkpoint_path)?.unwrap();
                    assert_eq!(checkpoint.snapshot_usn, Some(100));
                    assert_eq!(checkpoint.last_usn, Some(100));
                    assert_eq!(checkpoint.overlay_row_count, 0);
                }
                if mft_exists {
                    assert_eq!(std::fs::read(&paths.mft_path)?, mft);
                } else {
                    assert!(!paths.mft_path.exists());
                }
                if index_exists {
                    assert_eq!(
                        std::fs::read(&paths.base_index_path)?,
                        b"retained base index"
                    );
                } else {
                    assert!(paths.base_index_path.exists());
                }
            }
            Ok(())
        })
        .await
}

#[test]
fn snapshot_publication_only_advances_fresh_drives() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let old_paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
    std::fs::write(&old_paths.mft_path, b"old MFT")?;
    std::fs::write(&old_paths.base_index_path, b"old base")?;
    std::fs::write(&old_paths.overlay_index_path, b"old overlay")?;
    std::fs::write(&old_paths.checkpoint_path, b"old checkpoint")?;
    let request = SyncRequest {
        sync_dir: temp.path().to_path_buf(),
        drive_letters: vec![DriveLetter::C, DriveLetter::D, DriveLetter::E],
        if_exists: IfExistsOutputBehaviour::Skip,
        parallel: 1.into(),
        console_pid: None,
    };
    let work = request.prepare()?;
    assert_eq!(
        work.iter()
            .map(|(&drive, (_, decision))| (drive, *decision))
            .collect::<Vec<_>>(),
        [
            (DriveLetter::C, SyncDecision::Skip),
            (DriveLetter::D, SyncDecision::MftAndIndex),
            (DriveLetter::E, SyncDecision::MftAndIndex),
        ]
    );
    let cursors = FxHashMap::from_iter([(
        DriveLetter::D,
        IndexedJournalCursor {
            volume_serial_number: 42,
            journal_id: 9,
            next_usn: 200,
        },
    )]);
    // The acquisition/build stages are represented by valid published base states.
    for (info, decision) in work.values() {
        if *decision == SyncDecision::Skip {
            continue;
        }
        let graph = IndexedDriveGraph::from_records(
            info.drive_letter,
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
        )?;
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(info.drive_letter, Information::new::<byte>(0), 0),
            &[],
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation: Uuid::new_v4(),
            journal: cursors.get(&info.drive_letter).copied(),
            graph,
        }))
        .write_to_path(&info.base_index_path)?;
    }
    SyncRequest::publish_sidecars(&work)?;
    assert_eq!(
        std::fs::read(&old_paths.overlay_index_path)?,
        b"old overlay"
    );
    assert_eq!(
        std::fs::read(&old_paths.checkpoint_path)?,
        b"old checkpoint"
    );
    let fresh_paths = DriveArtifactInfo::new(temp.path(), DriveLetter::D);
    let fresh = load_checkpoint(&fresh_paths.checkpoint_path)?.unwrap();
    assert_eq!(fresh.volume_serial_number, Some(42));
    assert_eq!(fresh.journal_id, Some(9));
    assert_eq!(fresh.snapshot_usn, Some(200));
    assert_eq!(fresh.last_usn, Some(200));
    assert_eq!(fresh.overlay_row_count, 0);
    let snapshot_only =
        load_checkpoint(&DriveArtifactInfo::new(temp.path(), DriveLetter::E).checkpoint_path)?
            .unwrap();
    assert_eq!(snapshot_only.snapshot_usn, None);
    assert_eq!(snapshot_only.journal_id, None);
    Ok(())
}

#[tokio::test]
async fn cached_index_outputs_match_at_parallel_one_two_and_auto() -> eyre::Result<()> {
    crate::cancellation::CancellationToken::new()
        .with_async_scope(|scope| async move {
            let mut expected = Vec::new();
            let mut generations = BTreeSet::new();
            for parallel in [1, 2, 0] {
                let temp = tempfile::tempdir()?;
                let request = SyncRequest {
                    sync_dir: temp.path().to_path_buf(),
                    drive_letters: vec![DriveLetter::C, DriveLetter::D, DriveLetter::G],
                    if_exists: IfExistsOutputBehaviour::Skip,
                    parallel: parallel.into(),
                    console_pid: None,
                };
                for &drive in &request.drive_letters {
                    let info = DriveArtifactInfo::new(temp.path(), drive);
                    std::fs::write(&info.mft_path, crate::mft::sample_mft_records())?;
                }
                let work = request.prepare()?;
                assert!(
                    work.values()
                        .all(|(_, decision)| *decision == SyncDecision::Index),
                    "fixture must never open a volume"
                );
                request
                    .execute_drives(&work, &FxHashMap::default(), &scope)
                    .await?;
                let contents = work
                    .values()
                    .map(|(info, _)| {
                        let bytes = std::fs::read(&info.base_index_path)?;
                        let index = SearchIndexBytes::new(&bytes);
                        let Some(IndexState::Base(snapshot)) = index.state()? else {
                            eyre::bail!("Index build did not persist a base identity graph");
                        };
                        assert!(
                            generations.insert(snapshot.generation),
                            "Every rebuilt index requires a new generation"
                        );
                        let rows = index
                            .row_views()?
                            .map(|row| row.map(SearchIndexPathRowView::to_owned))
                            .collect::<eyre::Result<Vec<_>>>()?;
                        eyre::Ok((rows, snapshot.graph, snapshot.journal))
                    })
                    .collect::<eyre::Result<Vec<_>>>()?;
                if parallel == 1 {
                    expected = contents;
                } else {
                    assert_eq!(contents, expected);
                }
            }
            Ok(())
        })
        .await
}
