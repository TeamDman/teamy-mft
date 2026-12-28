use super::UsnEvent;
use super::UsnReadBatch;
use super::VolumeUsnJournalHandle;
use crate::cancellation::CancellationToken;
use windows::Win32::System::Ioctl::USN_RECORD_V2;

#[test]
fn accumulated_rename_and_hardlink_reasons_require_current_record() {
    let mut event = UsnEvent {
        frn: 42,
        parent_frn: 5,
        usn: 80,
        reason: 0,
        file_attributes: 0,
        timestamp_unix_ms: None,
        name: String::from("file"),
    };
    for (reason, expected) in [
        (super::USN_REASON_FILE_CREATE, false),
        (super::USN_REASON_FILE_DELETE, false),
        (super::USN_REASON_RENAME_OLD_NAME, false),
        (super::USN_REASON_RENAME_NEW_NAME, false),
        (super::USN_REASON_HARD_LINK_CHANGE, true),
        (
            super::USN_REASON_RENAME_OLD_NAME
                | super::USN_REASON_RENAME_NEW_NAME
                | super::USN_REASON_CLOSE,
            true,
        ),
    ] {
        event.reason = reason;
        assert_eq!(event.requires_record_reconciliation(), expected);
    }
}

fn journal_record(usn: u64) -> Vec<u8> {
    let name_offset = std::mem::offset_of!(USN_RECORD_V2, FileName);
    let mut record = vec![0; size_of::<USN_RECORD_V2>()];
    let record_length = u32::try_from(record.len()).unwrap();
    record[..4].copy_from_slice(&record_length.to_le_bytes());
    record[4..6].copy_from_slice(&2_u16.to_le_bytes());
    record[8..16].copy_from_slice(&42_u64.to_le_bytes());
    record[16..24].copy_from_slice(&5_u64.to_le_bytes());
    record[24..32].copy_from_slice(&usn.to_le_bytes());
    record[40..44].copy_from_slice(&super::USN_REASON_FILE_CREATE.to_le_bytes());
    record[56..58].copy_from_slice(&2_u16.to_le_bytes());
    record[58..60].copy_from_slice(&u16::try_from(name_offset).unwrap().to_le_bytes());
    record[name_offset..name_offset + 2].copy_from_slice(&u16::from(b'x').to_le_bytes());
    record
}

fn native_file_record_response(frn: u64) -> Vec<u8> {
    let mut record = vec![0; 512];
    record[..4].copy_from_slice(b"FILE");
    record[4..6].copy_from_slice(&0x30_u16.to_le_bytes());
    record[6..8].copy_from_slice(&2_u16.to_le_bytes());
    record[0x10..0x12].copy_from_slice(&u16::try_from(frn >> 48).unwrap().to_le_bytes());
    record[0x14..0x16].copy_from_slice(&0x38_u16.to_le_bytes());
    record[0x16..0x18].copy_from_slice(&1_u16.to_le_bytes());
    record[0x18..0x1c].copy_from_slice(&0x3c_u32.to_le_bytes());
    record[0x1c..0x20].copy_from_slice(&512_u32.to_le_bytes());
    record[0x2c..0x30].copy_from_slice(&u32::try_from(frn & 0xffff_ffff).unwrap().to_le_bytes());
    record[0x30..0x32].copy_from_slice(&0xaaaa_u16.to_le_bytes());
    record[0x38..0x3c].copy_from_slice(&u32::MAX.to_le_bytes());
    record[510..512].copy_from_slice(&0xaaaa_u16.to_le_bytes());
    let mut output = frn.to_le_bytes().to_vec();
    output.extend_from_slice(&512_u32.to_le_bytes());
    output.extend_from_slice(&record);
    output
}

#[test]
fn bounded_journal_window_excludes_new_activity_and_caps_cursor() -> eyre::Result<()> {
    let mut bytes = 250_u64.to_le_bytes().to_vec();
    bytes.extend_from_slice(&journal_record(40));
    bytes.extend_from_slice(&journal_record(80));
    bytes.extend_from_slice(&journal_record(100));
    bytes.extend_from_slice(&journal_record(200));
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        let batch = UsnReadBatch::from_buffer(&bytes, 50..100, &cancel)?;
        assert_eq!(batch.next_usn, 100);
        assert_eq!(
            batch
                .events
                .iter()
                .map(|event| event.usn)
                .collect::<Vec<_>>(),
            vec![80]
        );
        let empty = UsnReadBatch::from_buffer(&250_u64.to_le_bytes(), 80..100, &cancel)?;
        assert_eq!(empty.next_usn, 100);
        assert_eq!(empty.events, Vec::new());
        Ok(())
    })
}

#[test]
fn journal_batch_rejects_nonprogress_and_malformed_records() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|cancel| -> eyre::Result<()> {
        for advanced in [0_u64, 49, 50, u64::MAX] {
            let _error =
                UsnReadBatch::from_buffer(&advanced.to_le_bytes(), 50..100, &cancel).unwrap_err();
        }
        let mut truncated = 100_u64.to_le_bytes().to_vec();
        truncated.extend_from_slice(&8_u32.to_le_bytes());
        truncated.extend_from_slice(&2_u16.to_le_bytes());
        truncated.extend_from_slice(&0_u16.to_le_bytes());
        let _error = UsnReadBatch::from_buffer(&truncated, 50..100, &cancel).unwrap_err();
        let mut unsupported = 100_u64.to_le_bytes().to_vec();
        let mut record = journal_record(80);
        record[4..6].copy_from_slice(&4_u16.to_le_bytes());
        unsupported.extend_from_slice(&record);
        let _error = UsnReadBatch::from_buffer(&unsupported, 50..100, &cancel).unwrap_err();
        let mut future = 70_u64.to_le_bytes().to_vec();
        future.extend_from_slice(&journal_record(80));
        let _error = UsnReadBatch::from_buffer(&future, 50..100, &cancel).unwrap_err();
        Ok(())
    })
}

#[test]
fn native_record_response_checks_ordinal_sequence_and_payload_bounds() -> eyre::Result<()> {
    let requested = 0x0003_0000_0000_002a;
    let bytes = native_file_record_response(requested);
    let record = VolumeUsnJournalHandle::decode_file_record_output(requested, &bytes)?.unwrap();
    assert!(!record.is_directory);
    assert_eq!(record.links, Vec::new());
    assert!(
        VolumeUsnJournalHandle::decode_file_record_output(
            requested,
            &native_file_record_response(0x0003_0000_0000_0029)
        )?
        .is_none()
    );
    assert!(
        VolumeUsnJournalHandle::decode_file_record_output(
            requested,
            &native_file_record_response(0x0004_0000_0000_002a)
        )?
        .is_none()
    );
    for end in [0, 8, 11, 12, bytes.len() - 1] {
        let _error = VolumeUsnJournalHandle::decode_file_record_output(requested, &bytes[..end])
            .unwrap_err();
    }
    let mut oversized = bytes;
    oversized[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    let _error =
        VolumeUsnJournalHandle::decode_file_record_output(requested, &oversized).unwrap_err();
    Ok(())
}

fn native_1024_file_record_response(
    frn: u64,
    lsn: u64,
    usa_usn: u16,
    usa_saved: [u16; 2],
    names: &[(u64, u8, &str)],
    stamp_raw_usn: bool,
) -> Vec<u8> {
    let mut record = vec![0_u8; 1024];
    record[..4].copy_from_slice(b"FILE");
    record[4..6].copy_from_slice(&0x30_u16.to_le_bytes());
    record[6..8].copy_from_slice(&3_u16.to_le_bytes());
    record[0x08..0x10].copy_from_slice(&lsn.to_le_bytes());
    record[0x10..0x12].copy_from_slice(&u16::try_from(frn >> 48).unwrap().to_le_bytes());
    record[0x14..0x16].copy_from_slice(&0x38_u16.to_le_bytes());
    record[0x16..0x18].copy_from_slice(&1_u16.to_le_bytes());
    record[0x1c..0x20].copy_from_slice(&1024_u32.to_le_bytes());
    record[0x2c..0x30].copy_from_slice(&u32::try_from(frn & 0xffff_ffff).unwrap().to_le_bytes());
    record[0x30..0x32].copy_from_slice(&usa_usn.to_le_bytes());
    record[0x32..0x34].copy_from_slice(&usa_saved[0].to_le_bytes());
    record[0x34..0x36].copy_from_slice(&usa_saved[1].to_le_bytes());

    let mut offset = 0x38;
    for &(parent, namespace, name) in names {
        let utf16 = name.encode_utf16().collect::<Vec<_>>();
        let value_len = 0x42 + utf16.len() * 2;
        let attr_len = (24 + value_len + 7) & !7;
        let value_offset = offset + 24;
        record[offset..offset + 4].copy_from_slice(&0x30_u32.to_le_bytes());
        record[offset + 4..offset + 8]
            .copy_from_slice(&u32::try_from(attr_len).unwrap().to_le_bytes());
        record[offset + 16..offset + 20]
            .copy_from_slice(&u32::try_from(value_len).unwrap().to_le_bytes());
        record[offset + 20..offset + 22].copy_from_slice(&24_u16.to_le_bytes());
        record[value_offset..value_offset + 8].copy_from_slice(&parent.to_le_bytes());
        record[value_offset + 0x40] = u8::try_from(utf16.len()).unwrap();
        record[value_offset + 0x41] = namespace;
        for (idx, unit) in utf16.into_iter().enumerate() {
            let start = value_offset + 0x42 + idx * 2;
            record[start..start + 2].copy_from_slice(&unit.to_le_bytes());
        }
        offset += attr_len;
    }
    record[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    record[0x18..0x1c].copy_from_slice(&u32::try_from(offset + 8).unwrap().to_le_bytes());
    if stamp_raw_usn {
        let first_tail = [record[510], record[511]];
        let second_tail = [record[1022], record[1023]];
        record[0x32..0x34].copy_from_slice(&first_tail);
        record[0x34..0x36].copy_from_slice(&second_tail);
        record[510..512].copy_from_slice(&usa_usn.to_le_bytes());
        record[1022..1024].copy_from_slice(&usa_usn.to_le_bytes());
    }

    let mut output = frn.to_le_bytes().to_vec();
    output.extend_from_slice(&1024_u32.to_le_bytes());
    output.extend_from_slice(&record);
    output
}

#[test]
fn retry_accepts_dirty_in_memory_cached_record_with_stale_usa_spanning_sector_boundary()
-> eyre::Result<()> {
    use crate::domain::DriveLetter;
    use std::time::Duration;

    let frn = 0x0003_0000_0000_002a;
    // Build enough hard-link names so the live $FILE_NAME payload crosses byte offset 510..512,
    // while USA still contains stale values from a prior flush (simulating busy C: dirty cache).
    let long_a = "a".repeat(120);
    let long_b = "b".repeat(120);
    let dirty_response = native_1024_file_record_response(
        frn,
        9001,
        0x0007,
        [0x0000, 0x0000],
        &[(5, 1, &long_a), (5, 1, &long_b)],
        false,
    );
    // Sanity check: live bytes at 510..512 differ from both stale USN (0x0007) and stale saved (0x0000).
    let payload_start = 12;
    assert_ne!(
        &dirty_response[payload_start + 510..payload_start + 512],
        &0x0007_u16.to_le_bytes()
    );
    assert_ne!(
        &dirty_response[payload_start + 510..payload_start + 512],
        &0x0000_u16.to_le_bytes()
    );

    let mut attempts = 0usize;
    let record = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        frn,
        None,
        &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
        || {
            attempts += 1;
            Ok(Some(dirty_response.clone()))
        },
        |_| {},
    )?
    .expect("confirmed dirty cached record must decode cleanly");

    assert_eq!(attempts, 2, "must confirm dirty cached record on attempt 2");
    assert_eq!(record.links.len(), 2);
    assert_eq!(record.links[0].name, long_a);
    assert_eq!(record.links[1].name, long_b);
    Ok(())
}

#[test]
fn retry_does_not_corrupt_dirty_record_when_live_tail_coincidentally_matches_stale_usn()
-> eyre::Result<()> {
    use crate::domain::DriveLetter;
    use std::time::Duration;

    let frn = 0x0003_0000_0000_002a;
    // Choose a UTF-16LE space (' ' = 0x0020) that lands right across offset 510..512,
    // and set stale usa[0] = 0x0020 while usa[1] = 0x0000 (NUL) and usa[2] = 0x0000.
    // The old per-sector fixup loop would corrupt ' ' into '\0' and fail filename validation!
    let long_a = "x".repeat(120);
    let long_b = " ".repeat(120);
    let dirty_response = native_1024_file_record_response(
        frn,
        9002,
        0x0020,
        [0x0000, 0x0000],
        &[(5, 1, &long_a), (5, 1, &long_b)],
        false,
    );
    let payload_start = 12;
    assert_eq!(
        &dirty_response[payload_start + 510..payload_start + 512],
        &0x0020_u16.to_le_bytes()
    );
    assert_eq!(
        &dirty_response[payload_start + 1022..payload_start + 1024],
        &0x0000_u16.to_le_bytes()
    );

    let record = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        frn,
        None,
        &[Duration::ZERO, Duration::ZERO],
        || Ok(Some(dirty_response.clone())),
        |_| {},
    )?
    .expect("dirty cached record with coincident tail must not be corrupted by stale USA");
    assert!(record.links.iter().any(|link| link.name == long_b));
    Ok(())
}

#[test]
fn retry_recovers_from_transient_torn_read_and_fails_on_persistent_corruption() -> eyre::Result<()>
{
    use crate::domain::DriveLetter;
    use std::time::Duration;

    let frn = 0x0003_0000_0000_002a;
    let clean = native_1024_file_record_response(
        frn,
        100,
        0x1234,
        [0, 0],
        &[(5, 1, "recovered.txt")],
        true,
    );
    // Torn response: signature is BAAD on first attempt, then clean on second attempt.
    let mut torn = clean.clone();
    torn[12..16].copy_from_slice(b"BAAD");

    let mut attempts = 0usize;
    let recovered = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        frn,
        None,
        &[Duration::ZERO, Duration::ZERO],
        || {
            attempts += 1;
            Ok(Some(if attempts == 1 {
                torn.clone()
            } else {
                clean.clone()
            }))
        },
        |_| {},
    )?
    .expect("second attempt should recover from transient torn read");
    assert_eq!(attempts, 2);
    assert_eq!(recovered.links[0].name, "recovered.txt");

    // Persistently corrupt record exhausts all retries and reports FRN + attempt count.
    let mut fail_attempts = 0usize;
    let error = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        frn,
        None,
        &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
        || {
            fail_attempts += 1;
            Ok(Some(torn.clone()))
        },
        |_| {},
    )
    .expect_err("persistent BAAD record must fail after retries");
    assert_eq!(fail_attempts, 4);
    assert!(error.to_string().contains("after 4 attempts"), "{error:#}");
    Ok(())
}

#[test]
fn reused_extension_slot_and_zeroed_unallocated_slot_return_none_without_retrying()
-> eyre::Result<()> {
    use crate::domain::DriveLetter;
    use std::time::Duration;

    let requested = 0x0003_0000_0000_002a;
    // Slot reused by sequence 4 as an extension record with dirty fixups: must return Ok(None) immediately!
    let mut reused = native_1024_file_record_response(
        0x0004_0000_0000_002a,
        55,
        0x9999,
        [0x1111, 0x2222],
        &[(5, 1, "other.txt")],
        false,
    );
    reused[12 + 0x20..12 + 0x28].copy_from_slice(&0x0001_0000_0000_0099_u64.to_le_bytes());

    let mut attempts = 0usize;
    let result = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        requested,
        None,
        &[Duration::ZERO, Duration::ZERO],
        || {
            attempts += 1;
            Ok(Some(reused.clone()))
        },
        |_| {},
    )?;
    assert_eq!(result, None);
    assert_eq!(attempts, 1);

    // Zeroed unallocated payload must also return Ok(None) immediately without retrying.
    let mut zeroed = requested.to_le_bytes().to_vec();
    zeroed.extend_from_slice(&1024_u32.to_le_bytes());
    zeroed.extend_from_slice(&vec![0_u8; 1024]);
    attempts = 0;
    let result = VolumeUsnJournalHandle::read_file_record_with_retries(
        DriveLetter::C,
        requested,
        None,
        &[Duration::ZERO, Duration::ZERO],
        || {
            attempts += 1;
            Ok(Some(zeroed.clone()))
        },
        |_| {},
    )?;
    assert_eq!(result, None);
    assert_eq!(attempts, 1);
    Ok(())
}

#[test]
fn retry_observes_cancellation_during_backoff() {
    use crate::domain::DriveLetter;
    use std::time::Duration;

    let frn = 0x0003_0000_0000_002a;
    let mut bad = native_1024_file_record_response(frn, 1, 0x1111, [0, 0], &[], true);
    bad[12..16].copy_from_slice(b"BAAD");

    let token = CancellationToken::new();
    let mut attempts = 0usize;
    let result = token.with_scope(|cancel| {
        VolumeUsnJournalHandle::read_file_record_with_retries(
            DriveLetter::C,
            frn,
            Some(&cancel),
            &[Duration::from_millis(1), Duration::from_millis(1)],
            || {
                attempts += 1;
                Ok(Some(bad.clone()))
            },
            |_| {
                token.request_cancel("stop retry");
            },
        )
    });
    let _error = result.expect_err("cancellation during backoff must abort retries");
    assert_eq!(attempts, 1);
}

#[test]
fn file_id_low_bits_roundtrip() {
    let id = [1, 0, 0, 0, 0, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9];
    assert_eq!(UsnEvent::low_u64_from_file_id(id), 1);
}

#[test]
fn decode_usn_name_reads_utf16_payload() -> eyre::Result<()> {
    let record = [
        0u8, 0, 0, 0, 0, 0, // ignored prefix
        b'a', 0, b'b', 0, b'c', 0,
    ];
    assert_eq!(UsnEvent::decode_name(&record, 6, 6)?, "abc");
    Ok(())
}

#[test]
fn usn_v2_and_v3_records_decode_filetime_timestamp_to_unix_ms() -> eyre::Result<()> {
    use windows::Win32::System::Ioctl::USN_RECORD_V3;

    let unix_ms: i64 = 1_735_123_456_789;
    let filetime: i64 = 116_444_736_000_000_000 + unix_ms * 10_000;

    let mut v2 = journal_record(80);
    let ts_v2 = std::mem::offset_of!(USN_RECORD_V2, TimeStamp);
    v2[ts_v2..ts_v2 + 8].copy_from_slice(&filetime.to_le_bytes());
    let parsed_v2 = UsnEvent::from_record_v2(&v2)?;
    assert_eq!(parsed_v2.timestamp_unix_ms, Some(unix_ms));

    // Zero timestamp decodes to None.
    let v2_zero = UsnEvent::from_record_v2(&journal_record(80))?;
    assert_eq!(v2_zero.timestamp_unix_ms, None);

    let name_offset_v3 = std::mem::offset_of!(USN_RECORD_V3, FileName);
    let mut v3 = vec![0_u8; size_of::<USN_RECORD_V3>()];
    let v3_len = u32::try_from(v3.len())?;
    v3[..4].copy_from_slice(&v3_len.to_le_bytes());
    v3[4..6].copy_from_slice(&3_u16.to_le_bytes());
    let frn_off = std::mem::offset_of!(USN_RECORD_V3, FileReferenceNumber);
    let parent_off = std::mem::offset_of!(USN_RECORD_V3, ParentFileReferenceNumber);
    let usn_off = std::mem::offset_of!(USN_RECORD_V3, Usn);
    let ts_v3 = std::mem::offset_of!(USN_RECORD_V3, TimeStamp);
    let reason_off = std::mem::offset_of!(USN_RECORD_V3, Reason);
    let name_len_off = std::mem::offset_of!(USN_RECORD_V3, FileNameLength);
    let name_off_field = std::mem::offset_of!(USN_RECORD_V3, FileNameOffset);
    v3[frn_off..frn_off + 8].copy_from_slice(&42_u64.to_le_bytes());
    v3[parent_off..parent_off + 8].copy_from_slice(&5_u64.to_le_bytes());
    v3[usn_off..usn_off + 8].copy_from_slice(&90_i64.to_le_bytes());
    v3[ts_v3..ts_v3 + 8].copy_from_slice(&filetime.to_le_bytes());
    v3[reason_off..reason_off + 4].copy_from_slice(&super::USN_REASON_DATA_OVERWRITE.to_le_bytes());
    v3[name_len_off..name_len_off + 2].copy_from_slice(&2_u16.to_le_bytes());
    v3[name_off_field..name_off_field + 2]
        .copy_from_slice(&u16::try_from(name_offset_v3)?.to_le_bytes());
    v3[name_offset_v3..name_offset_v3 + 2].copy_from_slice(&u16::from(b'y').to_le_bytes());
    let parsed_v3 = UsnEvent::from_record_v3(&v3)?;
    assert_eq!(parsed_v3.frn, 42);
    assert_eq!(parsed_v3.parent_frn, 5);
    assert_eq!(parsed_v3.timestamp_unix_ms, Some(unix_ms));
    assert_eq!(parsed_v3.name, "y");
    Ok(())
}
