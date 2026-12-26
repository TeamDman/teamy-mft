use super::IndexState;
use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::search_index::IndexStateIdentity;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileLink;
use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use rustc_hash::FxHashMap;
use uuid::Uuid;

fn overlay() -> IndexState {
    IndexState::Overlay(IndexedDriveDelta {
        base_generation: Uuid::from_u128(17),
        journal: None,
        records: FxHashMap::from_iter([(
            42,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: None,
                size_bytes: None,
                links: vec![IndexedFileLink {
                    parent_frn: 5,
                    name: String::from("file"),
                    is_deleted: false,
                }],
            },
        )]),
    })
}

#[test]
fn base_state_roundtrips_full_identities_links_and_journal() -> eyre::Result<()> {
    let root_frn = 0x1234_0000_0000_0005;
    let nodes = FxHashMap::from_iter([
        (
            root_frn,
            IndexedFileRecord {
                is_directory: true,
                modified_unix_ms: Some(1_735_000_000_000),
                size_bytes: None,
                links: vec![],
            },
        ),
        (
            0xabcd_0000_0000_002a,
            IndexedFileRecord {
                is_directory: false,
                modified_unix_ms: Some(1_735_000_123_456),
                size_bytes: Some(98_765),
                links: vec![
                    IndexedFileLink {
                        parent_frn: root_frn,
                        name: String::from("café.txt"),
                        is_deleted: false,
                    },
                    IndexedFileLink {
                        parent_frn: 999,
                        name: String::from("old-name.txt"),
                        is_deleted: true,
                    },
                ],
            },
        ),
    ]);
    let state = IndexState::Base(IndexedDriveSnapshot {
        generation: Uuid::from_u128(123),
        journal: Some(IndexedJournalCursor {
            volume_serial_number: u32::MAX,
            journal_id: u64::MAX,
            next_usn: 456,
        }),
        graph: IndexedDriveGraph::from_records(DriveLetter::C, root_frn, nodes)?,
    });
    let bytes = state.encode()?;
    assert_eq!(IndexState::decode(&bytes)?, state);
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        assert_eq!(IndexState::decode_with_cancel(&bytes, &cancel)?, state);
        Ok(())
    })?;
    assert_eq!(
        IndexStateIdentity::decode(&bytes[..25])?,
        IndexStateIdentity::Base(Uuid::from_u128(123))
    );
    Ok(())
}

#[test]
fn overlay_state_roundtrips_replacement_records() -> eyre::Result<()> {
    let state = overlay();
    let bytes = state.encode()?;
    assert_eq!(IndexState::decode(&bytes)?, state);
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        assert_eq!(IndexState::decode_with_cancel(&bytes, &cancel)?, state);
        Ok(())
    })?;
    assert_eq!(
        IndexStateIdentity::decode(&bytes[..25])?,
        IndexStateIdentity::Overlay(Uuid::from_u128(17))
    );
    // Generation reads do not need the journal or any record payload.
    let _error = IndexState::decode(&bytes[..25]).unwrap_err();
    Ok(())
}

#[test]
fn record_scan_and_full_decode_observe_cancellation() -> eyre::Result<()> {
    let bytes = overlay().encode()?;
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        cancel.request_cancel("stop loading persisted identities");
        let mut cursor = 26;
        let scan_error = IndexState::read_records(&bytes, &mut cursor, Some(&cancel)).unwrap_err();
        assert!(
            scan_error
                .downcast_ref::<teamy_cancellation::CancellationError>()
                .is_some()
        );
        let decode_error = IndexState::decode_with_cancel(&bytes, &cancel).unwrap_err();
        assert!(
            decode_error
                .downcast_ref::<teamy_cancellation::CancellationError>()
                .is_some()
        );
        // Unscoped fixture parsing remains independent of process cancellation.
        assert_eq!(IndexState::decode(&bytes)?, overlay());
        Ok(())
    })
}

#[test]
fn state_encoding_is_independent_of_map_and_link_order() -> eyre::Result<()> {
    let IndexState::Overlay(mut left) = overlay() else {
        unreachable!()
    };
    left.records
        .get_mut(&42)
        .unwrap()
        .links
        .push(IndexedFileLink {
            parent_frn: 9,
            name: String::from("second"),
            is_deleted: true,
        });
    left.records.insert(
        77,
        IndexedFileRecord {
            is_directory: true,
            modified_unix_ms: None,
            size_bytes: None,
            links: vec![],
        },
    );
    let mut right = left.clone();
    let mut reversed = right.records.into_iter().collect::<Vec<_>>();
    reversed.reverse();
    right.records = reversed.into_iter().collect();
    right.records.get_mut(&42).unwrap().links.reverse();
    assert_eq!(
        IndexState::Overlay(left).encode()?,
        IndexState::Overlay(right).encode()?
    );
    Ok(())
}

#[test]
fn state_decoder_rejects_truncation_flags_lengths_and_trailing_bytes() -> eyre::Result<()> {
    let bytes = overlay().encode()?;
    for end in 0..bytes.len() {
        let message = format!("accepted truncated length {end}");
        let _error = IndexState::decode(&bytes[..end]).expect_err(&message);
    }
    for (offset, invalid) in [(0, b'?'), (8, 2), (25, 2), (42, 0x08), (59, 2), (64, 0xff)] {
        let mut corrupt = bytes.clone();
        corrupt[offset] = invalid;
        let message = format!("accepted corrupt byte at {offset}");
        let _error = IndexState::decode(&corrupt).expect_err(&message);
    }
    for range in [26..34, 43..51] {
        let mut corrupt = bytes.clone();
        corrupt[range].copy_from_slice(&u64::MAX.to_le_bytes());
        let _error = IndexState::decode(&corrupt).unwrap_err();
    }
    let mut corrupt = bytes.clone();
    corrupt[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
    let _error = IndexState::decode(&corrupt).unwrap_err();
    let mut trailing = bytes;
    trailing.push(0);
    let _error = IndexState::decode(&trailing).unwrap_err();
    Ok(())
}

#[test]
fn state_codec_rejects_duplicate_record_and_link_identities() -> eyre::Result<()> {
    let mut bytes = overlay().encode()?;
    let duplicate_record = bytes[34..].to_vec();
    bytes[26..34].copy_from_slice(&2_u64.to_le_bytes());
    bytes.extend_from_slice(&duplicate_record);
    let _error = IndexState::decode(&bytes).unwrap_err();

    let mut bytes = overlay().encode()?;
    let duplicate_link = bytes[51..].to_vec();
    bytes[43..51].copy_from_slice(&2_u64.to_le_bytes());
    bytes.extend_from_slice(&duplicate_link);
    let _error = IndexState::decode(&bytes).unwrap_err();

    let IndexState::Overlay(mut delta) = overlay() else {
        unreachable!()
    };
    let record = delta.records.get_mut(&42).unwrap();
    record.links.push(record.links[0].clone());
    let _error = IndexState::Overlay(delta).encode().unwrap_err();
    Ok(())
}
