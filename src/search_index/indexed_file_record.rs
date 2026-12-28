use crate::mft::fast_fixup::FixupState;
use crate::mft::fast_fixup::apply_fixup_in_place;
use crate::mft::filetime_to_unix_ms;
use crate::mft::mft_record::MftRecord;
use crate::mft::mft_record_reference::MftRecordReference;
use crate::mft::mft_sequence_number::MftSequenceNumber;
use crate::search_index::IndexedFileLink;
use bytes::Bytes;
use eyre::ContextCompat;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use teamy_cancellation::CancellationScope;

/// Names, directory status, and file metadata belonging to one full NTFS file reference.
///
/// The graph or delta map supplies the identity; its sequence distinguishes a reused
/// MFT slot from the previous file. Live and historical links coexist so a rename or
/// hard-link removal can update both the new path and the old path's deleted state.
/// Decoding and graph insertion validate components and parent/name uniqueness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFileRecord {
    /// Whether the record represents a directory whose link changes affect descendants.
    pub is_directory: bool,
    /// Last data-modification time from `$STANDARD_INFORMATION` or USN replay, in Unix milliseconds.
    pub modified_unix_ms: Option<i64>,
    /// Logical byte size of the unnamed `$DATA` stream for files (`None` for directories or unknown).
    pub size_bytes: Option<u64>,
    /// Current and historical names. An empty list contributes no resolvable path,
    /// except for the graph's root, whose drive path is supplied by the graph.
    pub links: Vec<IndexedFileLink>,
}

impl IndexedFileRecord {
    const ATTR_STANDARD_INFORMATION: u32 = 0x10;
    const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
    const ATTR_FILE_NAME: u32 = 0x30;
    const ATTR_DATA: u32 = 0x80;

    /// Read the full 64-bit NTFS file reference (record number + sequence number) from a
    /// raw `FILE` record header without touching sector fixups or attribute payloads.
    #[must_use]
    pub fn header_frn_if_file_record(bytes: &[u8]) -> Option<u64> {
        if bytes.len() < 0x30 || &bytes[..4] != b"FILE" {
            return None;
        }
        let sequence = u16::from_le_bytes([bytes[0x10], bytes[0x11]]);
        let record_number =
            u32::from_le_bytes([bytes[0x2c], bytes[0x2d], bytes[0x2e], bytes[0x2f]]);
        Some(
            MftRecordReference::from_parts(record_number.into(), MftSequenceNumber::new(sequence))
                .to_raw(),
        )
    }

    /// Read the `$LogFile` sequence number (LSN) from a raw `FILE` record header.
    #[must_use]
    pub fn record_lsn(bytes: &[u8]) -> Option<u64> {
        if bytes.len() < 0x30 || &bytes[..4] != b"FILE" {
            return None;
        }
        let raw = bytes.get(0x08..0x10)?.try_into().ok()?;
        Some(u64::from_le_bytes(raw))
    }

    /// Decode a single native NTFS record, accepting raw or already-restored sector tails.
    ///
    /// # Errors
    ///
    /// Returns an error for an incomplete record, invalid fixups or invalid file names.
    /// External `FILE_NAME` attributes and nonresident `ATTRIBUTE_LIST` values are rejected:
    /// this targeted reader cannot claim a complete link set without their extension records.
    pub fn from_record_bytes(bytes: &[u8]) -> eyre::Result<(u64, Self)> {
        let allocated_size = Self::validate_record_header_and_usa_bounds(bytes)?;
        let mut record_bytes = bytes[..allocated_size].to_vec();
        eyre::ensure!(
            apply_fixup_in_place(&mut record_bytes) != FixupState::Invalid,
            "Invalid NTFS file record sector fixups"
        );
        Self::decode_restored_record_bytes(record_bytes)
    }

    /// Decode an already-restored in-memory cached NTFS file record without applying USA fixups.
    ///
    /// `FSCTL_GET_NTFS_FILE_RECORD` reads `$Mft` pages from the Windows Cache Manager, where
    /// `ntfs.sys` already reverted USA sector fixups on paging read and mutates attributes in
    /// RAM without rewriting the USA header until the lazy writer flushes the dirty page to disk.
    /// Callers must only use this path after confirming the record came from the live NTFS cache
    /// (not raw un-fixed-up disk sectors).
    ///
    /// # Errors
    ///
    /// Returns an error if the header, USA layout, attributes, links, or `ATTRIBUTE_LIST`
    /// invariants fail validation.
    pub fn from_cached_record_bytes_without_fixups(bytes: &[u8]) -> eyre::Result<(u64, Self)> {
        let allocated_size = Self::validate_record_header_and_usa_bounds(bytes)?;
        let record_bytes = bytes[..allocated_size].to_vec();
        Self::decode_restored_record_bytes(record_bytes)
    }

    fn validate_record_header_and_usa_bounds(bytes: &[u8]) -> eyre::Result<usize> {
        eyre::ensure!(bytes.len() >= 0x30, "NTFS file record header is truncated");
        eyre::ensure!(&bytes[..4] == b"FILE", "Invalid NTFS file record signature");
        let allocated_size = usize::try_from(u32::from_le_bytes(bytes[0x1c..0x20].try_into()?))?;
        eyre::ensure!(
            allocated_size >= 512
                && allocated_size.is_multiple_of(512)
                && allocated_size <= bytes.len(),
            "Invalid NTFS file record allocated size {allocated_size}"
        );
        let usa_offset = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
        let usa_words = usize::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        eyre::ensure!(
            usa_words == allocated_size / 512 + 1,
            "Invalid NTFS file record update sequence array size"
        );
        let usa_end = usa_offset
            .checked_add(usa_words.saturating_mul(2))
            .ok_or_else(|| eyre::eyre!("NTFS file record update sequence array overflow"))?;
        eyre::ensure!(
            usa_offset >= 0x2a && usa_end <= allocated_size,
            "Invalid NTFS file record update sequence array bounds"
        );
        Ok(allocated_size)
    }

    fn decode_restored_record_bytes(record_bytes: Vec<u8>) -> eyre::Result<(u64, Self)> {
        let record = MftRecord::from_bytes_unchecked(Bytes::from(record_bytes));
        eyre::ensure!(
            record.get_base_reference_raw() == 0,
            "Native record reconciliation received an extension record; resync the drive"
        );
        let decoded = Self::from_mft_records(&record, std::iter::empty())?;
        for attribute in record
            .iter_attributes()
            .filter(|attribute| attribute.get_attr_type() == Self::ATTR_ATTRIBUTE_LIST)
        {
            eyre::ensure!(
                !attribute.get_is_non_resident(),
                "Native record reconciliation cannot resolve a nonresident ATTRIBUTE_LIST; resync the drive"
            );
            let mut list = attribute
                .get_resident_content()
                .wrap_err("Invalid resident ATTRIBUTE_LIST")?;
            while !list.is_empty() {
                eyre::ensure!(list.len() >= 26, "Truncated ATTRIBUTE_LIST entry");
                let attribute_type = u32::from_le_bytes(list[..4].try_into()?);
                let length = usize::from(u16::from_le_bytes(list[4..6].try_into()?));
                eyre::ensure!(
                    length >= 26 && length <= list.len(),
                    "Invalid ATTRIBUTE_LIST entry size"
                );
                let referenced_frn = u64::from_le_bytes(list[16..24].try_into()?);
                eyre::ensure!(
                    attribute_type != Self::ATTR_FILE_NAME || referenced_frn == decoded.0,
                    "Native record reconciliation cannot resolve external FILE_NAME attributes; resync the drive"
                );
                list = &list[length..];
            }
        }
        Ok(decoded)
    }

    /// Decode a base record and its extensions after sector fixups have been applied.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed records, mismatched extensions or invalid file names.
    pub fn from_mft_records<'a>(
        record: &MftRecord,
        extensions: impl IntoIterator<Item = &'a MftRecord>,
    ) -> eyre::Result<(u64, Self)> {
        let (mut names, mut modified_unix_ms, mut size_bytes) =
            Self::attributes_from_mft_record(record)?;
        eyre::ensure!(
            record.get_base_reference_raw() == 0,
            "Expected a base NTFS file record"
        );
        let frn = MftRecordReference::from_parts(
            record.get_record_number(),
            MftSequenceNumber::new(record.get_sequence_number()),
        )
        .to_raw();
        let base_is_deleted = record.is_deleted();
        for extension in extensions {
            let (extension_names, extension_modified, extension_size) =
                Self::attributes_from_mft_record(extension)?;
            eyre::ensure!(
                extension.get_base_reference_raw() == frn,
                "Extension record does not belong to file reference {frn}"
            );
            names.extend(extension_names);
            // Ignore metadata from freed extension records while the base record is live.
            if base_is_deleted || !extension.is_deleted() {
                if modified_unix_ms.is_none() {
                    modified_unix_ms = extension_modified;
                }
                if size_bytes.is_none() {
                    size_bytes = extension_size;
                }
            }
        }
        let parents_with_full_names = names
            .iter()
            .filter(|(_, namespace, _, _)| *namespace != 2)
            .map(|(parent, _, _, _)| *parent)
            .collect::<FxHashSet<_>>();
        let is_directory = record.flags().is_directory();
        if is_directory {
            // Keep directories distinct from 0-byte files.
            size_bytes = None;
        }
        let mut links = BTreeMap::<(u64, String), bool>::new();
        for (parent, namespace, name, extent_is_deleted) in names {
            let is_deleted = base_is_deleted || extent_is_deleted;
            // Drop short DOS aliases while preserving every distinct non-DOS name.
            if namespace == 2 && parents_with_full_names.contains(&parent) {
                continue;
            }
            // The root's self-link does not contribute a component to projected paths.
            if is_directory && *record.get_record_number() == 5 && matches!(name.as_str(), "." | "")
            {
                continue;
            }
            links
                .entry((parent, name))
                .and_modify(|deleted| *deleted &= is_deleted)
                .or_insert(is_deleted);
        }
        let node = Self {
            is_directory,
            modified_unix_ms,
            size_bytes,
            links: links
                .into_iter()
                .map(|((parent_frn, name), is_deleted)| IndexedFileLink {
                    parent_frn,
                    name,
                    is_deleted,
                })
                .collect(),
        };
        node.validate()?;
        Ok((frn, node))
    }

    #[expect(
        clippy::type_complexity,
        reason = "single-pass attribute scan returns raw names plus optional mtime and unnamed $DATA size directly"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "single-pass NTFS attribute scanner handles $STANDARD_INFORMATION, $FILE_NAME, and resident/non-resident $DATA inline"
    )]
    fn attributes_from_mft_record(
        record: &MftRecord,
    ) -> eyre::Result<(Vec<(u64, u8, String, bool)>, Option<i64>, Option<u64>)> {
        eyre::ensure!(record.len() >= 0x30, "NTFS file record header is truncated");
        eyre::ensure!(
            &record[..4] == b"FILE",
            "Invalid NTFS file record signature"
        );
        let used_size = usize::try_from(record.get_used_size())?;
        let mut offset = usize::from(record.get_first_attribute_offset());
        eyre::ensure!(
            used_size <= record.len() && offset >= 0x30 && offset + 4 <= used_size,
            "Invalid NTFS file record attribute bounds"
        );
        let mut names = Vec::new();
        let mut modified_unix_ms = None;
        let mut size_bytes = None;
        loop {
            let header = record
                .get(offset..used_size)
                .wrap_err("Missing NTFS attribute terminator")?;
            eyre::ensure!(header.len() >= 4, "Truncated NTFS attribute type");
            let attribute_type = u32::from_le_bytes(header[..4].try_into()?);
            if attribute_type == u32::MAX {
                break;
            }
            eyre::ensure!(header.len() >= 16, "Truncated NTFS attribute header");
            let length = usize::try_from(u32::from_le_bytes(header[4..8].try_into()?))?;
            eyre::ensure!(
                length >= 16 && length.is_multiple_of(8) && length <= header.len(),
                "Invalid NTFS attribute size {length}"
            );
            match attribute_type {
                Self::ATTR_STANDARD_INFORMATION => {
                    eyre::ensure!(
                        header[8] == 0 && length >= 24,
                        "Invalid resident STANDARD_INFORMATION attribute"
                    );
                    let value_length =
                        usize::try_from(u32::from_le_bytes(header[16..20].try_into()?))?;
                    let value_offset = usize::from(u16::from_le_bytes(header[20..22].try_into()?));
                    eyre::ensure!(
                        value_offset >= 24
                            && value_length >= 16
                            && value_offset <= length
                            && value_length <= length - value_offset,
                        "Invalid STANDARD_INFORMATION attribute value bounds"
                    );
                    let value = &header[value_offset..value_offset + value_length];
                    let modified_filetime = u64::from_le_bytes(value[0x08..0x10].try_into()?);
                    if modified_unix_ms.is_none() {
                        modified_unix_ms = filetime_to_unix_ms(modified_filetime);
                    }
                }
                Self::ATTR_FILE_NAME => {
                    eyre::ensure!(
                        header[8] == 0 && length >= 24,
                        "Invalid resident FILE_NAME attribute"
                    );
                    let value_length =
                        usize::try_from(u32::from_le_bytes(header[16..20].try_into()?))?;
                    let value_offset = usize::from(u16::from_le_bytes(header[20..22].try_into()?));
                    eyre::ensure!(
                        value_offset >= 24
                            && value_length >= 0x42
                            && value_offset <= length
                            && value_length <= length - value_offset,
                        "Invalid FILE_NAME attribute value bounds"
                    );
                    let value = &header[value_offset..value_offset + value_length];
                    let name_length = usize::from(value[0x40]);
                    eyre::ensure!(
                        0x42 + name_length * 2 <= value.len(),
                        "Truncated FILE_NAME text"
                    );
                    let utf16 = value[0x42..0x42 + name_length * 2]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|unit| u16::from_le_bytes(*unit))
                        .collect::<Vec<_>>();
                    names.push((
                        u64::from_le_bytes(value[..8].try_into()?),
                        value[0x41],
                        String::from_utf16_lossy(&utf16),
                        record.is_deleted(),
                    ));
                }
                Self::ATTR_DATA if header[9] == 0 && size_bytes.is_none() => {
                    if header[8] == 0 {
                        eyre::ensure!(length >= 24, "Invalid resident DATA attribute header");
                        let value_length = u32::from_le_bytes(header[16..20].try_into()?);
                        let value_offset =
                            usize::from(u16::from_le_bytes(header[20..22].try_into()?));
                        eyre::ensure!(
                            value_offset >= 24
                                && value_offset <= length
                                && usize::try_from(value_length)? <= length - value_offset,
                            "Invalid resident DATA attribute value bounds"
                        );
                        size_bytes = Some(u64::from(value_length));
                    } else {
                        eyre::ensure!(length >= 0x40, "Invalid non-resident DATA attribute header");
                        let starting_vcn = u64::from_le_bytes(header[0x10..0x18].try_into()?);
                        // Only the first extent (starting_vcn == 0) stores the stream's real_size.
                        if starting_vcn == 0 {
                            size_bytes = Some(u64::from_le_bytes(header[0x30..0x38].try_into()?));
                        }
                    }
                }
                _ => {}
            }
            offset += length;
        }
        Ok((names, modified_unix_ms, size_bytes))
    }

    /// # Errors
    ///
    /// Returns an error for invalid components or duplicate parent/name links.
    pub fn validate(&self) -> eyre::Result<()> {
        self.validate_inner(None)
    }

    /// # Errors
    ///
    /// Returns an error for invalid components, duplicate links or cancellation.
    pub fn validate_with_cancel(&self, cancel: &CancellationScope) -> eyre::Result<()> {
        self.validate_inner(Some(cancel))
    }

    fn validate_inner(&self, cancel: Option<&CancellationScope>) -> eyre::Result<()> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        eyre::ensure!(
            !(self.is_directory && self.size_bytes.is_some()),
            "Indexed NTFS directory record must not carry a file byte size"
        );
        let mut names = FxHashSet::default();
        for link in &self.links {
            if let Some(cancel) = cancel {
                cancel.bail_if_cancelled()?;
            }
            eyre::ensure!(
                !link.name.is_empty()
                    && !matches!(link.name.as_str(), "." | "..")
                    && !link.name.contains(['\\', '/', '\0']),
                "Invalid indexed NTFS file name {:?}",
                link.name
            );
            eyre::ensure!(
                names.insert((link.parent_frn, &link.name)),
                "Duplicate indexed NTFS file name {:?} for parent {}",
                link.name,
                link.parent_frn
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
