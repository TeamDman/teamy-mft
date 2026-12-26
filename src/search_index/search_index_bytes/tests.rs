use super::ParsedSearchIndex;
use super::SearchIndexBytes;
use super::SearchIndexBytesMut;
use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::search_index::IndexState;
use crate::search_index::IndexStateIdentity;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_MAGIC;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use eyre::ContextCompat;
use rustc_hash::FxHashMap;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

const VIRTUAL_SNAPSHOT_TEST_PATH: &str = "Q:\\__TEAMY_MFT_VIRTUAL_SNAPSHOT_FIXTURE__\\a.txt";

#[test]
fn state_decode_observes_cancellation_even_without_metadata() -> eyre::Result<()> {
    let bytes = SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(0),
        0,
    ))
    .into_inner()?;
    let index = SearchIndexBytes::new(&bytes);
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        assert_eq!(index.state_with_cancel(&cancel)?, None);
        cancel.request_cancel("stop daemon startup");
        let error = index.state_with_cancel(&cancel).unwrap_err();
        assert!(
            error
                .downcast_ref::<teamy_cancellation::CancellationError>()
                .is_some()
        );
        assert_eq!(index.state()?, None);
        Ok(())
    })
}

#[test]
fn persisted_state_roundtrips_without_changing_query_rows() -> eyre::Result<()> {
    let rows = vec![SearchIndexPathRow {
        path: String::from("C:\\one.txt").into(),
        has_deleted_entries: true,
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    }];
    let journal = IndexedJournalCursor {
        volume_serial_number: 9,
        journal_id: 8,
        next_usn: 100,
    };
    let state = IndexState::Overlay(IndexedDriveDelta {
        base_generation: Uuid::from_u128(31),
        journal: Some(journal),
        records: FxHashMap::default(),
    });
    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 1),
        &rows,
    )?
    .with_state(state.clone())
    .into_inner()?;
    let index = SearchIndexBytes::new(&bytes);
    assert_eq!(
        index.header()?.state_len,
        u64::try_from(state.encode()?.len())?
    );
    assert_eq!(index.state()?, Some(state));
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        assert_eq!(index.state_with_cancel(&cancel)?, index.state()?);
        Ok(())
    })?;
    assert_eq!(index.journal_cursor()?, Some(journal));
    assert_eq!(
        index.state_identity()?,
        Some(IndexStateIdentity::Overlay(Uuid::from_u128(31)))
    );
    assert_eq!(
        index
            .row_views()?
            .map(|row| row.map(super::SearchIndexPathRowView::to_owned))
            .collect::<eyre::Result<Vec<_>>>()?,
        rows
    );

    let mut malformed_state = bytes;
    // The cursor-presence byte is outside the fixed generation prefix.
    malformed_state[super::SEARCH_INDEX_HEADER_LEN + 25] = 2;
    let index = SearchIndexBytes::new(&malformed_state);
    let _error = index.state().unwrap_err();
    let _error = index.journal_cursor().unwrap_err();
    assert_eq!(
        index.state_identity()?,
        Some(IndexStateIdentity::Overlay(Uuid::from_u128(31)))
    );
    assert_eq!(index.parse_trusted_for_query()?.row_views().count(), 1);
    Ok(())
}

#[test]
fn state_length_is_bounded_before_slicing_or_body_parsing() -> eyre::Result<()> {
    let original = SearchIndexBytesMut::new(SearchIndexHeader::new(
        DriveLetter::C,
        Information::new::<byte>(0),
        0,
    ))
    .into_inner()?;
    for length in [u64::MAX, u64::try_from(original.len())?] {
        let mut bytes = original.clone();
        bytes[29..37].copy_from_slice(&length.to_le_bytes());
        let index = SearchIndexBytes::new(&bytes);
        let _error = index.header().unwrap_err();
        let _error = index.state().unwrap_err();
        let _error = index.state_identity().unwrap_err();
        let _error = index.parse().unwrap_err();
    }
    let mut bytes = original;
    let remaining = u64::try_from(bytes.len() - super::SEARCH_INDEX_HEADER_LEN)?;
    bytes[29..37].copy_from_slice(&remaining.to_le_bytes());
    let _error = SearchIndexBytes::new(&bytes).parse().unwrap_err();
    Ok(())
}

#[test]
fn old_versions_are_rejected_before_current_header_or_body_parsing() -> eyre::Result<()> {
    let mut bytes = SEARCH_INDEX_MAGIC.to_vec();
    bytes.extend_from_slice(&7_u16.to_le_bytes());
    let index = SearchIndexBytes::new(&bytes);
    assert_eq!(index.version()?, 7);
    assert!(
        index
            .header()
            .unwrap_err()
            .to_string()
            .contains("Unsupported search index version 7")
    );
    assert!(
        index
            .parse()
            .unwrap_err()
            .to_string()
            .contains("Unsupported search index version 7")
    );
    Ok(())
}

#[test]
fn segment_dictionary_and_parent_chain_roundtrip() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\src\\target\\foo.txt").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\target\\bar.txt").into(),
            has_deleted_entries: true,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let search_index_bytes = SearchIndexBytes::new(&bytes);
    let parsed = search_index_bytes.parse()?;
    let trie = parsed.trie();

    assert!(trie.get("target").is_some());
    assert!(trie.get("src").is_some());
    assert!(trie.get("pkg").is_some());

    let views = parsed.row_views().collect::<eyre::Result<Vec<_>>>()?;
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].path().as_str(), "C:\\src\\target\\foo.txt");
    assert_eq!(
        views[0]
            .segment_views()
            .map(|segment| segment.normalized)
            .collect::<Vec<_>>(),
        vec!["foo.txt", "target", "src", "c:"]
    );
    assert_eq!(views[1].path().as_str(), "C:\\pkg\\target\\bar.txt");
    assert!(views[1].has_deleted_entries);
    assert_eq!(
        parsed
            .postings(segment_id_for(&parsed, "target")?)?
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(
        parsed
            .postings(segment_id_for(&parsed, "src")?)?
            .collect::<Vec<_>>(),
        vec![0]
    );
    assert_eq!(
        parsed
            .postings(segment_id_for(&parsed, "pkg")?)?
            .collect::<Vec<_>>(),
        vec![1]
    );

    Ok(())
}

#[test]
fn snapshot_small_index_bytes_v10_roundtrips() -> eyre::Result<()> {
    let rows = vec![SearchIndexPathRow {
        path: String::from(VIRTUAL_SNAPSHOT_TEST_PATH).into(),
        has_deleted_entries: false,
        frn: Some((2_u64 << 48) | 0x0063),
        modified_unix_ms: Some(1_735_000_123_456),
        size_bytes: Some(4096),
    }];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(7),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;

    let search_index_bytes = SearchIndexBytes::new(&bytes);
    assert_eq!(search_index_bytes.version()?, SEARCH_INDEX_VERSION);

    let parsed_rows = search_index_bytes
        .row_views()?
        .map(|row| row.map(|view| view.path()))
        .collect::<eyre::Result<Vec<_>>>()?;
    assert_eq!(parsed_rows.len(), 1);
    assert_eq!(parsed_rows[0].as_str(), VIRTUAL_SNAPSHOT_TEST_PATH);

    assert!(
        search_index_bytes
            .trie()?
            .get("__teamy_mft_virtual_snapshot_fixture__")
            .is_some()
    );
    assert!(search_index_bytes.trie()?.get("a.txt").is_some());

    let parsed = search_index_bytes.parse_trusted_for_query()?;
    assert_eq!(
        parsed
            .extension_postings(".txt")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![0])
    );

    Ok(())
}

#[test]
fn trusted_query_parse_matches_validated_parse_for_well_formed_index() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\src\\flower.jar").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\trees.zip").into(),
            has_deleted_entries: true,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let search_index_bytes = SearchIndexBytes::new(&bytes);

    let validated = search_index_bytes.parse()?;
    let trusted = search_index_bytes.parse_trusted_for_query()?;

    assert_eq!(validated.row_count(), trusted.row_count());
    assert_eq!(validated.segment_count(), trusted.segment_count());
    assert_eq!(
        validated
            .extension_postings(".jar")?
            .map(Iterator::collect::<Vec<_>>),
        trusted
            .extension_postings(".jar")?
            .map(Iterator::collect::<Vec<_>>)
    );
    assert_eq!(
        validated
            .row_views()
            .map(|row| row.map(|view| view.path()))
            .collect::<eyre::Result<Vec<_>>>()?,
        trusted
            .row_views()
            .map(|row| row.map(|view| view.path()))
            .collect::<eyre::Result<Vec<_>>>()?
    );

    Ok(())
}

#[test]
fn extension_postings_group_segments_by_normalized_suffix() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\src\\flower.jar").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\trees.jar").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\notes.txt").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse_trusted_for_query()?;

    assert_eq!(
        parsed
            .extension_postings(".jar")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![0, 1])
    );
    assert_eq!(
        parsed
            .extension_postings(".txt")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![2])
    );
    assert_eq!(
        parsed
            .extension_postings(".zip")?
            .map(Iterator::collect::<Vec<_>>),
        None
    );

    Ok(())
}

#[test]
fn extension_postings_match_only_terminal_segments() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\repo\\project.git").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\repo\\.git\\objects\\pack\\pack-a.rev").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\repo\\.git\\refs\\remotes\\origin\\main").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse_trusted_for_query()?;

    assert_eq!(
        parsed
            .extension_postings(".git")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![0])
    );

    Ok(())
}

#[test]
fn trigram_postings_group_segments_by_normalized_trigram() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\src\\flower.jar").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\flowchart.txt").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\pkg\\trees.zip").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse_trusted_for_query()?;

    assert_eq!(
        parsed
            .trigram_postings(*b"flo")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![
            segment_id_for(&parsed, "flower.jar")?,
            segment_id_for(&parsed, "flowchart.txt")?
        ])
    );
    assert_eq!(
        parsed
            .trigram_postings(*b"owe")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![segment_id_for(&parsed, "flower.jar")?])
    );
    assert_eq!(
        parsed
            .trigram_postings(*b"zip")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![segment_id_for(&parsed, "trees.zip")?])
    );
    assert!(parsed.trigram_postings(*b"xyz")?.is_none());

    Ok(())
}

#[test]
fn normalized_segment_trie_groups_all_display_casing_variants() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("C:\\Repo\\README.md").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\Other\\readme.md").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\Third\\ReadMe.MD").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse()?;

    let segment_ids = parsed
        .segment_ids_for_normalized("readme.md")?
        .expect("readme.md should exist in normalized segment trie")
        .collect::<Vec<_>>();
    assert_eq!(segment_ids.len(), 3);
    assert!(parsed.segment_ids_for_normalized("missing.md")?.is_none());

    let cached_layout = SearchIndexBytes::new(&bytes).parse_trusted_layout()?;
    let rebound = ParsedSearchIndex::from_cached_layout(&bytes, cached_layout)?;
    assert_eq!(
        rebound
            .segment_ids_for_normalized("readme.md")?
            .map(Iterator::collect::<Vec<_>>),
        Some(segment_ids)
    );
    Ok(())
}

#[test]
fn bracketed_token_postings_index_raw_and_prefixed_ids() -> eyre::Result<()> {
    let rows = vec![
        SearchIndexPathRow {
            path: String::from("I:\\YouTube\\Song [yt_dQw4w9WgXcQ].mkv").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("D:\\Legacy\\Song [dQw4w9WgXcQ].mp4").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from(
                "G:\\State\\events\\x\\18\\1893204912345678901\\20261225T050000Z.dl.completed.[x_1893204912345678901].json",
            )
            .into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from("C:\\Archive\\Clip [ig_C8xYz_12345].mp4").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(123),
            rows.len() as u64,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse()?;

    assert_eq!(
        parsed
            .bracketed_token_postings("yt_dqw4w9wgxcq")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![0])
    );
    assert_eq!(
        parsed
            .bracketed_token_postings("dqw4w9wgxcq")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![0, 1])
    );
    assert_eq!(
        parsed
            .bracketed_token_postings("x_1893204912345678901")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![2])
    );
    assert_eq!(
        parsed
            .bracketed_token_postings("1893204912345678901")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![2])
    );
    assert_eq!(
        parsed
            .bracketed_token_postings("c8xyz_12345")?
            .map(Iterator::collect::<Vec<_>>),
        Some(vec![3])
    );
    assert!(parsed.bracketed_token_postings("doesnotexist")?.is_none());

    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "v10 metadata round-trip test verifies valid encoding, O(1)/O(log N) lookups, and corruption diagnostics on one fixture"
)]
fn v10_metadata_and_frn_index_roundtrip_and_corruption_checks() -> eyre::Result<()> {
    let hardlink_frn = (5_u64 << 48) | 0x002a;
    let dir_frn = (1_u64 << 48) | 0x0010;
    let empty_frn = (2_u64 << 48) | 0x0011;
    let rows = vec![
        SearchIndexPathRow {
            path: String::from(r"C:\Dir").into(),
            has_deleted_entries: false,
            frn: Some(dir_frn),
            modified_unix_ms: Some(0),
            size_bytes: None,
        },
        SearchIndexPathRow {
            path: String::from(r"C:\Dir\link_a.bin").into(),
            has_deleted_entries: false,
            frn: Some(hardlink_frn),
            modified_unix_ms: Some(1_735_123_456_789),
            size_bytes: Some(65_536),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\Dir\link_b.bin").into(),
            has_deleted_entries: false,
            frn: Some(hardlink_frn),
            modified_unix_ms: Some(1_735_123_456_789),
            size_bytes: Some(65_536),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\Dir\empty_old.txt").into(),
            has_deleted_entries: true,
            frn: Some(empty_frn),
            modified_unix_ms: Some(-86_400_000),
            size_bytes: Some(0),
        },
        SearchIndexPathRow {
            path: String::from(r"C:\Dir\no_meta.txt").into(),
            has_deleted_entries: false,
            frn: None,
            modified_unix_ms: None,
            size_bytes: None,
        },
    ];

    let bytes = SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(4096),
            u64::try_from(rows.len())?,
        ),
        &rows,
    )?
    .into_inner()?;
    let parsed = SearchIndexBytes::new(&bytes).parse()?;

    let decoded = parsed
        .row_views()
        .map(|row| row.map(super::SearchIndexPathRowView::to_owned))
        .collect::<eyre::Result<Vec<_>>>()?;
    assert_eq!(decoded, rows);

    // Direct O(1) per-row metadata accessors match full row views.
    assert_eq!(parsed.row_frn(0)?, Some(dir_frn));
    assert_eq!(parsed.row_modified_unix_ms(0)?, Some(0));
    assert_eq!(parsed.row_size_bytes(0)?, None);
    assert_eq!(parsed.row_frn(3)?, Some(empty_frn));
    assert_eq!(parsed.row_modified_unix_ms(3)?, Some(-86_400_000));
    assert_eq!(parsed.row_size_bytes(3)?, Some(0));
    assert_eq!(parsed.row_frn(4)?, None);
    assert_eq!(parsed.row_modified_unix_ms(4)?, None);
    assert_eq!(parsed.row_size_bytes(4)?, None);

    // O(log N) FRN lookup returns both hard links and empty for missing FRN.
    assert_eq!(parsed.row_indices_for_frn(hardlink_frn), vec![1, 2]);
    assert_eq!(parsed.row_indices_for_frn(dir_frn), vec![0]);
    assert_eq!(parsed.row_indices_for_frn(empty_frn), vec![3]);
    assert_eq!(parsed.row_indices_for_frn(999_999), Vec::<u32>::new());

    // Corrupting reserved terminal flags fails validated parsing.
    let mut bad_flags = bytes.clone();
    let flag_offset = parsed.cached_layout().terminal_offset + 4;
    bad_flags[flag_offset] |= 0x80;
    assert!(
        SearchIndexBytes::new(&bad_flags)
            .parse()
            .unwrap_err()
            .to_string()
            .contains("invalid metadata flags")
    );

    // Corrupting absent size payload fails validated parsing.
    let mut bad_absent = bytes.clone();
    let absent_size_offset = parsed.cached_layout().terminal_offset + 21;
    bad_absent[absent_size_offset] = 1;
    assert!(
        SearchIndexBytes::new(&bad_absent)
            .parse()
            .unwrap_err()
            .to_string()
            .contains("absent size payload")
    );

    // Corrupting FRN table row mapping fails validated parsing.
    let first_frn_row_offset = parsed.cached_layout().frn_index_offset + 8;
    let mut bad_frn_map = bytes;
    bad_frn_map[first_frn_row_offset..first_frn_row_offset + 4]
        .copy_from_slice(&4_u32.to_le_bytes());
    assert!(
        SearchIndexBytes::new(&bad_frn_map)
            .parse()
            .unwrap_err()
            .to_string()
            .contains("FRN entry")
    );

    // v9 indexes are rejected cleanly with unsupported version diagnostic.
    let mut v9_prefix = SEARCH_INDEX_MAGIC.to_vec();
    v9_prefix.extend_from_slice(&9_u16.to_le_bytes());
    assert!(
        SearchIndexBytes::new(&v9_prefix)
            .parse()
            .unwrap_err()
            .to_string()
            .contains("Unsupported search index version 9")
    );
    Ok(())
}

fn segment_id_for(parsed: &ParsedSearchIndex<'_>, normalized: &str) -> eyre::Result<u32> {
    let segment_id = parsed
        .segment_views()
        .position(|segment| segment.normalized == normalized)
        .wrap_err_with(|| format!("missing segment {normalized}"))?;
    Ok(u32::try_from(segment_id)?)
}
