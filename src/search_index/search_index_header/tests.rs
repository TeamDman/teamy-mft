use super::SearchIndexHeader;
use crate::domain::DriveLetter;
use crate::search_index::SearchIndexFlags;
use uom::si::information::byte;
use uom::si::usize::Information;

#[test]
fn typed_header_preserves_the_binary_layout_and_full_length_range() -> eyre::Result<()> {
    for source_bytes in [0, 123, usize::MAX] {
        let header =
            SearchIndexHeader::new(DriveLetter::Z, Information::new::<byte>(source_bytes), 45);
        let mut bytes = Vec::new();
        header.write_to(&mut bytes)?;

        assert_eq!(bytes.len(), 37);
        assert_eq!(&bytes[..8], b"TMFTIDX\0");
        assert_eq!(&bytes[8..13], &[10, 0, 0, 0, b'Z']);
        assert_eq!(&bytes[13..21], &u64::try_from(source_bytes)?.to_le_bytes());
        assert_eq!(&bytes[21..29], &45_u64.to_le_bytes());
        assert_eq!(&bytes[29..37], &0_u64.to_le_bytes());
        let mut extended = Vec::new();
        header.extend_vec(&mut extended)?;
        assert_eq!(extended, bytes);
        let parsed = SearchIndexHeader::decode(&bytes)?;
        assert_eq!(parsed, header);
        assert_eq!(parsed.flags, SearchIndexFlags::Reserved);
        assert_eq!(parsed.source_mft_len.get::<byte>(), source_bytes);
    }
    Ok(())
}

#[test]
fn header_parsing_rejects_nonzero_reserved_flags() -> eyre::Result<()> {
    let mut bytes = Vec::new();
    SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 0).write_to(&mut bytes)?;

    for invalid in [1_u16, 2, 0x8000, u16::MAX] {
        bytes[SearchIndexHeader::FLAGS_BYTES].copy_from_slice(&invalid.to_le_bytes());
        let error = SearchIndexHeader::decode(&bytes).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid search index header flags")
        );
    }
    Ok(())
}

#[test]
fn header_parsing_rejects_invalid_drive_bytes() -> eyre::Result<()> {
    let mut bytes = Vec::new();
    SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 0)
        .write_to(&mut bytes)?;
    let drive_offset = SearchIndexHeader::DRIVE_LETTER_OFFSET;

    for invalid in [0, b'0', b'?', b':', 0x80, 0xff] {
        bytes[drive_offset] = invalid;
        let error = SearchIndexHeader::decode(&bytes).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Invalid search index header drive letter")
        );
    }
    Ok(())
}

#[test]
fn stale_version_prefix_retains_drive_hint_without_accepting_the_old_header() -> eyre::Result<()> {
    let mut bytes = Vec::new();
    SearchIndexHeader::new(DriveLetter::Z, Information::new::<byte>(0), 0).write_to(&mut bytes)?;
    bytes[SearchIndexHeader::VERSION_BYTES].copy_from_slice(&7_u16.to_le_bytes());
    bytes.truncate(SearchIndexHeader::DRIVE_LETTER_OFFSET + 1);
    assert_eq!(SearchIndexHeader::read_version(&bytes)?, 7);
    assert_eq!(
        SearchIndexHeader::drive_letter_hint(&bytes),
        Some(DriveLetter::Z)
    );
    let _error = SearchIndexHeader::decode(&bytes).unwrap_err();
    bytes.truncate(SearchIndexHeader::VERSION_PREFIX_LEN);
    assert_eq!(SearchIndexHeader::drive_letter_hint(&bytes), None);
    Ok(())
}
