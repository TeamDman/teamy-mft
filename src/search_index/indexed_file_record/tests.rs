use super::*;

fn record_bytes(number: u32, sequence: u16, directory: bool, names: &[(u64, u8, &str)]) -> Vec<u8> {
    let mut bytes = vec![0_u8; 1024];
    bytes[..4].copy_from_slice(b"FILE");
    bytes[4..6].copy_from_slice(&0x30_u16.to_le_bytes());
    bytes[6..8].copy_from_slice(&3_u16.to_le_bytes());
    bytes[0x10..0x12].copy_from_slice(&sequence.to_le_bytes());
    bytes[0x14..0x16].copy_from_slice(&0x38_u16.to_le_bytes());
    bytes[0x16..0x18].copy_from_slice(&(if directory { 3_u16 } else { 1_u16 }).to_le_bytes());
    bytes[0x1c..0x20].copy_from_slice(&1024_u32.to_le_bytes());
    bytes[0x2c..0x30].copy_from_slice(&number.to_le_bytes());
    bytes[0x30..0x32].copy_from_slice(&0xaaaa_u16.to_le_bytes());
    let mut offset = 0x38;
    for &(parent, namespace, name) in names {
        let name = name.encode_utf16().collect::<Vec<_>>();
        let value_len = 0x42 + name.len() * 2;
        let attribute_len = (24 + value_len + 7) & !7;
        let value_offset = offset + 24;
        bytes[offset..offset + 4].copy_from_slice(&0x30_u32.to_le_bytes());
        bytes[offset + 4..offset + 8]
            .copy_from_slice(&u32::try_from(attribute_len).unwrap().to_le_bytes());
        bytes[offset + 16..offset + 20]
            .copy_from_slice(&u32::try_from(value_len).unwrap().to_le_bytes());
        bytes[offset + 20..offset + 22].copy_from_slice(&24_u16.to_le_bytes());
        bytes[value_offset..value_offset + 8].copy_from_slice(&parent.to_le_bytes());
        bytes[value_offset + 0x40] = u8::try_from(name.len()).unwrap();
        bytes[value_offset + 0x41] = namespace;
        for (index, code_unit) in name.into_iter().enumerate() {
            let start = value_offset + 0x42 + index * 2;
            bytes[start..start + 2].copy_from_slice(&code_unit.to_le_bytes());
        }
        offset += attribute_len;
    }
    bytes[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    bytes[0x18..0x1c].copy_from_slice(&u32::try_from(offset + 8).unwrap().to_le_bytes());
    let first_tail = [bytes[510], bytes[511]];
    let second_tail = [bytes[1022], bytes[1023]];
    bytes[0x32..0x34].copy_from_slice(&first_tail);
    bytes[0x34..0x36].copy_from_slice(&second_tail);
    bytes
}

#[test]
fn retains_same_parent_hard_links_and_suppresses_dos_aliases() {
    let parent = (7_u64 << 48) | 0x0005;
    let bytes = record_bytes(
        42,
        3,
        false,
        &[
            (parent, 1, "first-name.txt"),
            (parent, 2, "FIRST-~1.TXT"),
            (parent, 1, "second-name.txt"),
            (parent, 3, "first-name.txt"),
        ],
    );
    let (frn, record) = IndexedFileRecord::from_record_bytes(&bytes).unwrap();
    assert_eq!(frn, (3_u64 << 48) | 0x002a);
    assert_eq!(
        record
            .links
            .iter()
            .map(|link| (link.parent_frn, link.name.as_str(), link.is_deleted))
            .collect::<Vec<_>>(),
        vec![
            (parent, "first-name.txt", false),
            (parent, "second-name.txt", false),
        ]
    );
}

#[test]
fn dos_only_parent_retains_its_name_without_dropping_other_parents() {
    let bytes = record_bytes(
        42,
        1,
        false,
        &[
            (5, 1, "long-name.txt"),
            (5, 2, "LONG-N~1.TXT"),
            (10, 2, "ONLYDOS.TXT"),
        ],
    );
    let (_, record) = IndexedFileRecord::from_record_bytes(&bytes).unwrap();
    assert_eq!(
        record
            .links
            .iter()
            .map(|link| (link.parent_frn, link.name.as_str()))
            .collect::<Vec<_>>(),
        vec![(5, "long-name.txt"), (10, "ONLYDOS.TXT"),]
    );
}

#[test]
fn root_self_link_is_not_an_indexed_component() {
    let root_frn = (8_u64 << 48) | 0x0005;
    let bytes = record_bytes(5, 8, true, &[(root_frn, 3, ".")]);
    let (frn, record) = IndexedFileRecord::from_record_bytes(&bytes).unwrap();
    assert_eq!(frn, root_frn);
    assert!(record.is_directory);
    assert_eq!(record.links, Vec::new());
}

#[test]
fn raw_and_restored_sector_tails_decode_identically() {
    let mut raw = record_bytes(42, 1, false, &[(5, 1, "file.txt")]);
    let (_, expected) = IndexedFileRecord::from_record_bytes(&raw).unwrap();
    let marker = [raw[0x30], raw[0x31]];
    raw[510..512].copy_from_slice(&marker);
    raw[1022..1024].copy_from_slice(&marker);
    let (_, actual) = IndexedFileRecord::from_record_bytes(&raw).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn invalid_fixup_or_incomplete_native_record_is_rejected() {
    let bytes = record_bytes(42, 1, false, &[(5, 1, "file.txt")]);
    let error = IndexedFileRecord::from_record_bytes(&bytes[..512]).unwrap_err();
    assert!(error.to_string().contains("allocated size"));
    let mut torn = bytes.clone();
    torn[510..512].copy_from_slice(&0xbbbb_u16.to_le_bytes());
    let error = IndexedFileRecord::from_record_bytes(&torn).unwrap_err();
    assert!(error.to_string().contains("sector fixups"));
    let mut invalid_usa_size = bytes;
    invalid_usa_size[6..8].copy_from_slice(&4_u16.to_le_bytes());
    let error = IndexedFileRecord::from_record_bytes(&invalid_usa_size).unwrap_err();
    assert!(error.to_string().contains("array size"));
}

#[test]
fn deleted_record_marks_all_names_deleted() {
    let mut bytes = record_bytes(42, 1, false, &[(5, 1, "first.txt"), (5, 1, "second.txt")]);
    bytes[0x16..0x18].copy_from_slice(&0_u16.to_le_bytes());
    let (_, record) = IndexedFileRecord::from_record_bytes(&bytes).unwrap();
    assert_eq!(record.links.len(), 2);
    assert!(record.links.iter().all(|link| link.is_deleted));
}

#[test]
fn names_cannot_escape_one_projected_component() {
    for name in ["", ".", "..", "one\\two", "one/two", "nul\0name"] {
        let bytes = record_bytes(42, 1, false, &[(5, 1, name)]);
        let error = IndexedFileRecord::from_record_bytes(&bytes).unwrap_err();
        assert!(error.to_string().contains("Invalid indexed NTFS file name"));
    }
}

#[test]
fn full_graph_merges_extension_names_under_base_identity() {
    use crate::cancellation::CancellationToken;
    use crate::domain::DriveLetter;
    use crate::mft::mft_file::MftFile;
    use crate::search_index::IndexedDriveGraph;

    CancellationToken::new()
        .with_scope(|scope| {
            let root_frn = (1_u64 << 48) | 0x0005;
            let base_frn = (3_u64 << 48) | 0x002a;
            let mut snapshot = record_bytes(5, 1, true, &[(root_frn, 3, ".")]);
            snapshot.extend(record_bytes(
                42,
                3,
                false,
                &[(root_frn, 1, "first-name.txt")],
            ));
            let mut extension = record_bytes(
                43,
                9,
                false,
                &[
                    (root_frn, 2, "FIRST-~1.TXT"),
                    (root_frn, 1, "second-name.txt"),
                ],
            );
            extension[0x20..0x28].copy_from_slice(&base_frn.to_le_bytes());
            snapshot.extend(extension);
            let mft = MftFile::from_vec(snapshot).unwrap();
            let graph =
                IndexedDriveGraph::from_mft_with_cancel(DriveLetter::C, &mft, &scope).unwrap();
            assert_eq!(graph.records().len(), 2);
            assert_eq!(
                graph.records()[&base_frn]
                    .links
                    .iter()
                    .map(|link| link.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["first-name.txt", "second-name.txt"]
            );
            assert_eq!(graph.path_state(&r"C:\first-name.txt".into()), Some(true));
            assert_eq!(graph.path_state(&r"C:\second-name.txt".into()), Some(true));
            assert_eq!(graph.path_state(&r"C:\FIRST-~1.TXT".into()), None);
            eyre::Ok(())
        })
        .unwrap();
}

#[test]
fn targeted_reconciliation_rejects_external_or_nonresident_attribute_lists() {
    let mut bytes = record_bytes(42, 3, false, &[(5, 1, "first.txt")]);
    let used_size =
        usize::try_from(u32::from_le_bytes(bytes[0x18..0x1c].try_into().unwrap())).unwrap();
    let offset = used_size - 8;
    bytes[offset..offset + 4].copy_from_slice(&0x20_u32.to_le_bytes());
    bytes[offset + 4..offset + 8].copy_from_slice(&56_u32.to_le_bytes());
    bytes[offset + 16..offset + 20].copy_from_slice(&32_u32.to_le_bytes());
    bytes[offset + 20..offset + 22].copy_from_slice(&24_u16.to_le_bytes());
    let list_offset = offset + 24;
    bytes[list_offset..list_offset + 4].copy_from_slice(&0x30_u32.to_le_bytes());
    bytes[list_offset + 4..list_offset + 6].copy_from_slice(&32_u16.to_le_bytes());
    bytes[list_offset + 16..list_offset + 24]
        .copy_from_slice(&((9_u64 << 48) | 0x002b).to_le_bytes());
    bytes[offset + 56..offset + 60].copy_from_slice(&u32::MAX.to_le_bytes());
    bytes[0x18..0x1c].copy_from_slice(&u32::try_from(offset + 64).unwrap().to_le_bytes());
    let error = IndexedFileRecord::from_record_bytes(&bytes).unwrap_err();
    assert!(error.to_string().contains("external FILE_NAME"));
    bytes[offset + 8] = 1;
    let error = IndexedFileRecord::from_record_bytes(&bytes).unwrap_err();
    assert!(error.to_string().contains("nonresident ATTRIBUTE_LIST"));
}

#[test]
fn malformed_file_name_attribute_is_rejected_instead_of_becoming_missing_link() {
    let mut bytes = record_bytes(42, 1, false, &[(5, 1, "file.txt")]);
    bytes[0x38 + 20..0x38 + 22].copy_from_slice(&900_u16.to_le_bytes());
    let error = IndexedFileRecord::from_record_bytes(&bytes).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("FILE_NAME attribute value bounds")
    );
}

#[test]
fn freed_extension_names_are_historical_and_do_not_override_live_duplicate() {
    let base_frn = (3_u64 << 48) | 0x002a;
    let base = MftRecord::from_bytes_unchecked(Bytes::from(record_bytes(
        42,
        3,
        false,
        &[(5, 1, "current.txt")],
    )));
    let mut extension = record_bytes(43, 9, false, &[(5, 1, "old.txt"), (5, 1, "current.txt")]);
    extension[0x20..0x28].copy_from_slice(&base_frn.to_le_bytes());
    extension[0x16..0x18].copy_from_slice(&0_u16.to_le_bytes());
    let extension = MftRecord::from_bytes_unchecked(Bytes::from(extension));
    let (_, record) = IndexedFileRecord::from_mft_records(&base, [&extension]).unwrap();
    assert_eq!(
        record
            .links
            .iter()
            .map(|link| (link.name.as_str(), link.is_deleted))
            .collect::<Vec<_>>(),
        vec![("current.txt", false), ("old.txt", true)]
    );
}

#[test]
fn deleted_base_marks_even_an_unreleased_extension_name_deleted() {
    let base_frn = (3_u64 << 48) | 0x002a;
    let mut base = record_bytes(42, 3, false, &[(5, 1, "current.txt")]);
    base[0x16..0x18].copy_from_slice(&0_u16.to_le_bytes());
    let base = MftRecord::from_bytes_unchecked(Bytes::from(base));
    let mut extension = record_bytes(43, 9, false, &[(5, 1, "overflow.txt")]);
    extension[0x20..0x28].copy_from_slice(&base_frn.to_le_bytes());
    let extension = MftRecord::from_bytes_unchecked(Bytes::from(extension));
    let (_, record) = IndexedFileRecord::from_mft_records(&base, [&extension]).unwrap();
    assert_eq!(record.links.len(), 2);
    assert!(record.links.iter().all(|link| link.is_deleted));
}
