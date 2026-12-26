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

const UNIX_EPOCH_FILETIME: u64 = 116_444_736_000_000_000;

fn append_raw_attribute(record: &mut [u8], attr_bytes: &[u8]) {
    assert_eq!(attr_bytes.len() % 8, 0);
    let used_size =
        usize::try_from(u32::from_le_bytes(record[0x18..0x1c].try_into().unwrap())).unwrap();
    // Overwrite the 0xFFFF_FFFF end marker (which starts 8 bytes before used_size in record_bytes).
    let offset = used_size - 8;
    record[offset..offset + attr_bytes.len()].copy_from_slice(attr_bytes);
    let end_offset = offset + attr_bytes.len();
    record[end_offset..end_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    record[0x18..0x1c].copy_from_slice(&u32::try_from(end_offset + 8).unwrap().to_le_bytes());
    let first_tail = [record[510], record[511]];
    let second_tail = [record[1022], record[1023]];
    record[0x32..0x34].copy_from_slice(&first_tail);
    record[0x34..0x36].copy_from_slice(&second_tail);
}

fn make_standard_info_attr(created_filetime: u64, modified_filetime: u64) -> Vec<u8> {
    let value_len = 48_usize;
    let attr_len = 24 + value_len;
    let mut attr = vec![0_u8; attr_len];
    attr[0..4].copy_from_slice(&0x10_u32.to_le_bytes());
    attr[4..8].copy_from_slice(&u32::try_from(attr_len).unwrap().to_le_bytes());
    attr[16..20].copy_from_slice(&u32::try_from(value_len).unwrap().to_le_bytes());
    attr[20..22].copy_from_slice(&24_u16.to_le_bytes());
    attr[24..32].copy_from_slice(&created_filetime.to_le_bytes());
    attr[32..40].copy_from_slice(&modified_filetime.to_le_bytes());
    attr
}

fn make_resident_data_attr(name: &str, content_len: usize) -> Vec<u8> {
    let name_units = name.encode_utf16().collect::<Vec<_>>();
    let name_offset = 24_usize;
    let value_offset = name_offset + name_units.len() * 2;
    let attr_len = (value_offset + content_len + 7) & !7;
    let mut attr = vec![0_u8; attr_len];
    attr[0..4].copy_from_slice(&0x80_u32.to_le_bytes());
    attr[4..8].copy_from_slice(&u32::try_from(attr_len).unwrap().to_le_bytes());
    attr[8] = 0;
    attr[9] = u8::try_from(name_units.len()).unwrap();
    attr[10..12].copy_from_slice(&u16::try_from(name_offset).unwrap().to_le_bytes());
    attr[16..20].copy_from_slice(&u32::try_from(content_len).unwrap().to_le_bytes());
    attr[20..22].copy_from_slice(&u16::try_from(value_offset).unwrap().to_le_bytes());
    for (idx, unit) in name_units.into_iter().enumerate() {
        attr[name_offset + idx * 2..name_offset + idx * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    attr
}

fn make_non_resident_data_attr(name: &str, starting_vcn: u64, real_size: u64) -> Vec<u8> {
    let name_units = name.encode_utf16().collect::<Vec<_>>();
    let attr_len = (0x40 + name_units.len() * 2 + 7) & !7;
    let mut attr = vec![0_u8; attr_len];
    attr[0..4].copy_from_slice(&0x80_u32.to_le_bytes());
    attr[4..8].copy_from_slice(&u32::try_from(attr_len).unwrap().to_le_bytes());
    attr[8] = 1;
    attr[9] = u8::try_from(name_units.len()).unwrap();
    attr[10..12].copy_from_slice(&0x40_u16.to_le_bytes());
    attr[0x10..0x18].copy_from_slice(&starting_vcn.to_le_bytes());
    attr[0x28..0x30].copy_from_slice(&real_size.to_le_bytes());
    attr[0x30..0x38].copy_from_slice(&real_size.to_le_bytes());
    attr[0x38..0x40].copy_from_slice(&real_size.to_le_bytes());
    for (idx, unit) in name_units.into_iter().enumerate() {
        attr[0x40 + idx * 2..0x40 + idx * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    attr
}

#[test]
fn extracts_standard_information_mtime_and_resident_data_size() {
    let modified_ms: i64 = 1_735_123_456_789;
    let modified_ft = UNIX_EPOCH_FILETIME + u64::try_from(modified_ms).unwrap() * 10_000;
    let mut bytes = record_bytes(42, 3, false, &[(5, 1, "hello.txt")]);
    append_raw_attribute(
        &mut bytes,
        &make_standard_info_attr(UNIX_EPOCH_FILETIME, modified_ft),
    );
    // Named ADS must be ignored in favor of the unnamed $DATA stream.
    append_raw_attribute(&mut bytes, &make_resident_data_attr("Zone.Identifier", 99));
    append_raw_attribute(&mut bytes, &make_resident_data_attr("", 37));

    let (_, record) = IndexedFileRecord::from_record_bytes(&bytes).unwrap();
    assert_eq!(record.modified_unix_ms, Some(modified_ms));
    assert_eq!(record.size_bytes, Some(37));

    // Empty resident file yields Some(0), distinct from directories (None).
    let mut empty_file = record_bytes(43, 1, false, &[(5, 1, "empty.txt")]);
    append_raw_attribute(
        &mut empty_file,
        &make_standard_info_attr(0, UNIX_EPOCH_FILETIME - 5_000_000),
    );
    append_raw_attribute(&mut empty_file, &make_resident_data_attr("", 0));
    let (_, empty_record) = IndexedFileRecord::from_record_bytes(&empty_file).unwrap();
    assert_eq!(empty_record.modified_unix_ms, Some(-500));
    assert_eq!(empty_record.size_bytes, Some(0));

    // Directory always reports size_bytes: None even if a $DATA attribute exists, and zero FILETIME yields None.
    let mut dir = record_bytes(44, 1, true, &[(5, 1, "subdir")]);
    append_raw_attribute(&mut dir, &make_standard_info_attr(0, 0));
    append_raw_attribute(&mut dir, &make_resident_data_attr("", 12));
    let (_, dir_record) = IndexedFileRecord::from_record_bytes(&dir).unwrap();
    assert!(dir_record.is_directory);
    assert_eq!(dir_record.modified_unix_ms, None);
    assert_eq!(dir_record.size_bytes, None);
}

#[test]
fn extracts_non_resident_data_real_size_and_ignores_continuation_extents() {
    let base_frn = (3_u64 << 48) | 0x002a;
    let modified_ms: i64 = 1_735_200_000_000;
    let modified_ft = UNIX_EPOCH_FILETIME + u64::try_from(modified_ms).unwrap() * 10_000;
    let mut base = record_bytes(42, 3, false, &[(5, 1, "video.mkv")]);
    append_raw_attribute(
        &mut base,
        &make_standard_info_attr(UNIX_EPOCH_FILETIME, modified_ft),
    );
    // Continuation extent (starting_vcn > 0) has real_size == 0 and must be ignored.
    append_raw_attribute(&mut base, &make_non_resident_data_attr("", 1024, 0));
    // Named non-resident ADS must also be ignored.
    append_raw_attribute(&mut base, &make_non_resident_data_attr("extra", 0, 999));

    let mut live_ext = record_bytes(43, 1, false, &[]);
    live_ext[0x20..0x28].copy_from_slice(&base_frn.to_le_bytes());
    append_raw_attribute(
        &mut live_ext,
        &make_non_resident_data_attr("", 0, 8_589_934_592),
    );

    // Freed extension carrying stale size must not override a live base record.
    let mut freed_ext = record_bytes(44, 1, false, &[]);
    freed_ext[0x20..0x28].copy_from_slice(&base_frn.to_le_bytes());
    freed_ext[0x16..0x18].copy_from_slice(&0_u16.to_le_bytes());
    append_raw_attribute(&mut freed_ext, &make_non_resident_data_attr("", 0, 111));

    let base_rec = MftRecord::from_bytes_unchecked(Bytes::from(base));
    let freed_rec = MftRecord::from_bytes_unchecked(Bytes::from(freed_ext));
    let live_rec = MftRecord::from_bytes_unchecked(Bytes::from(live_ext));
    let (_, record) =
        IndexedFileRecord::from_mft_records(&base_rec, [&freed_rec, &live_rec]).unwrap();
    assert_eq!(record.modified_unix_ms, Some(modified_ms));
    assert_eq!(record.size_bytes, Some(8_589_934_592));
}

#[test]
fn rejects_malformed_standard_information_and_data_bounds() {
    let mut bad_std_info = record_bytes(42, 1, false, &[(5, 1, "a.txt")]);
    let mut attr = make_standard_info_attr(UNIX_EPOCH_FILETIME, UNIX_EPOCH_FILETIME);
    attr[16..20].copy_from_slice(&8_u32.to_le_bytes()); // shorter than 16 bytes
    append_raw_attribute(&mut bad_std_info, &attr);
    let error = IndexedFileRecord::from_record_bytes(&bad_std_info).unwrap_err();
    assert!(error.to_string().contains("STANDARD_INFORMATION"));

    let mut bad_nonres_data = record_bytes(42, 1, false, &[(5, 1, "b.txt")]);
    let mut short_nonres = vec![0_u8; 32];
    short_nonres[0..4].copy_from_slice(&0x80_u32.to_le_bytes());
    short_nonres[4..8].copy_from_slice(&32_u32.to_le_bytes());
    short_nonres[8] = 1;
    append_raw_attribute(&mut bad_nonres_data, &short_nonres);
    let error = IndexedFileRecord::from_record_bytes(&bad_nonres_data).unwrap_err();
    assert!(error.to_string().contains("non-resident DATA"));
}
