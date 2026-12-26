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
