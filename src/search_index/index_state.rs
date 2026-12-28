use crate::domain::DriveLetter;
use crate::search_index::IndexStateIdentity;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileLink;
use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::index_state_identity::INDEX_STATE_IDENTITY_LEN;
use crate::search_index::index_state_identity::INDEX_STATE_MAGIC;
use eyre::Context;
use rustc_hash::FxHashMap;
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellationScope;

/// Replayable state published atomically with a base or overlay query index.
///
/// Query rows alone cannot reconstruct file identities or later directory moves.
/// This payload retains those identities and their journal position in the same
/// file as the query rows, so restart cannot observe a newer cursor with older data.
/// The codec rejects invalid components and duplicate identities; generation and
/// journal continuity are checked when the base and overlay are loaded together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexState {
    /// Complete identity graph built from one MFT acquisition.
    Base(IndexedDriveSnapshot),
    /// Cumulative replacements since the named base generation.
    Overlay(IndexedDriveDelta),
}

impl IndexState {
    const RECORD_FLAG_DIRECTORY: u8 = 1 << 0;
    const RECORD_FLAG_HAS_MODIFIED_UNIX_MS: u8 = 1 << 1;
    const RECORD_FLAG_HAS_SIZE_BYTES: u8 = 1 << 2;
    const RECORD_FLAGS_MASK: u8 = Self::RECORD_FLAG_DIRECTORY
        | Self::RECORD_FLAG_HAS_MODIFIED_UNIX_MS
        | Self::RECORD_FLAG_HAS_SIZE_BYTES;
    const RECORD_PREFIX_LEN: usize = size_of::<u64>() + size_of::<u8>() + size_of::<u64>();
    const LINK_PREFIX_LEN: usize = size_of::<u64>() + size_of::<u8>() + size_of::<u32>();

    /// Encode persisted state in deterministic record and link order.
    ///
    /// # Errors
    ///
    /// Returns an error when record counts or names exceed their encoded lengths,
    /// or a record contains duplicate parent/name links.
    pub fn encode(&self) -> eyre::Result<Vec<u8>> {
        self.encode_inner(None)
    }

    pub(super) fn encode_inner(&self, cancel: Option<&CancellationScope>) -> eyre::Result<Vec<u8>> {
        self.encode_with_progress(cancel, &mut |_, _| {})
    }

    pub(super) fn encode_with_progress(
        &self,
        cancel: Option<&CancellationScope>,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> eyre::Result<Vec<u8>> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        let mut bytes = INDEX_STATE_MAGIC.to_vec();
        match self {
            Self::Base(snapshot) => {
                bytes.push(0);
                bytes.extend_from_slice(snapshot.generation.as_bytes());
                Self::write_journal(&mut bytes, snapshot.journal);
                bytes.push(u8::from(snapshot.graph.drive_letter));
                bytes.extend_from_slice(&snapshot.graph.root_frn.to_le_bytes());
                Self::write_records(&mut bytes, snapshot.graph.records(), cancel, on_progress)?;
            }
            Self::Overlay(delta) => {
                bytes.push(1);
                bytes.extend_from_slice(delta.base_generation.as_bytes());
                Self::write_journal(&mut bytes, delta.journal);
                Self::write_records(&mut bytes, &delta.records, cancel, on_progress)?;
            }
        }
        Ok(bytes)
    }

    /// Decode file identities and the journal cursor represented by this index.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed state, unsupported flags, duplicate identities,
    /// invalid UTF-8, invalid graph links or trailing payload bytes.
    pub fn decode(bytes: &[u8]) -> eyre::Result<Self> {
        Self::decode_inner(bytes, None)
    }

    /// Decode persisted identities while observing cancellation through record and link scans.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed state or when cancellation interrupts decoding
    /// or reconstruction of the graph's parent lookup cache.
    pub fn decode_with_cancel(bytes: &[u8], cancel: &CancellationScope) -> eyre::Result<Self> {
        Self::decode_inner(bytes, Some(cancel))
    }

    fn decode_inner(bytes: &[u8], cancel: Option<&CancellationScope>) -> eyre::Result<Self> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        let identity = IndexStateIdentity::decode(bytes)?;
        let journal = IndexedJournalCursor::decode_state_prefix(bytes)?;
        let mut cursor = INDEX_STATE_IDENTITY_LEN
            + size_of::<u8>()
            + usize::from(journal.is_some()) * IndexedJournalCursor::ENCODED_LEN;
        let state = match identity {
            IndexStateIdentity::Base(generation) => {
                let drive_letter =
                    DriveLetter::try_from(Self::read_array::<1>(bytes, &mut cursor)?[0])?;
                let root_frn = u64::from_le_bytes(Self::read_array(bytes, &mut cursor)?);
                let nodes = Self::read_records(bytes, &mut cursor, cancel)?;
                let graph = match cancel {
                    Some(cancel) => IndexedDriveGraph::from_records_with_cancel(
                        drive_letter,
                        root_frn,
                        nodes,
                        cancel,
                    )?,
                    None => IndexedDriveGraph::from_records(drive_letter, root_frn, nodes)?,
                };
                Self::Base(IndexedDriveSnapshot {
                    generation,
                    journal,
                    graph,
                })
            }
            IndexStateIdentity::Overlay(base_generation) => Self::Overlay(IndexedDriveDelta {
                base_generation,
                journal,
                records: Self::read_records(bytes, &mut cursor, cancel)?,
            }),
        };
        eyre::ensure!(
            cursor == bytes.len(),
            "Trailing persisted index state bytes"
        );
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        Ok(state)
    }

    fn write_journal(bytes: &mut Vec<u8>, journal: Option<IndexedJournalCursor>) {
        if let Some(journal) = journal {
            bytes.push(1);
            bytes.extend_from_slice(&journal.volume_serial_number.to_le_bytes());
            bytes.extend_from_slice(&journal.journal_id.to_le_bytes());
            bytes.extend_from_slice(&journal.next_usn.to_le_bytes());
        } else {
            bytes.push(0);
        }
    }

    fn write_records(
        bytes: &mut Vec<u8>,
        records: &FxHashMap<u64, IndexedFileRecord>,
        cancel: Option<&CancellationScope>,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> eyre::Result<()> {
        let total = u64::try_from(records.len())?;
        bytes.extend_from_slice(&total.to_le_bytes());
        let mut records = records.iter().collect::<Vec<_>>();
        records.sort_unstable_by_key(|(frn, _)| **frn);
        on_progress(0, total);
        let mut last_report = Instant::now();
        for (index, (&frn, record)) in records.into_iter().enumerate() {
            match cancel {
                Some(cancel) => record.validate_with_cancel(cancel)?,
                None => record.validate()?,
            }
            bytes.extend_from_slice(&frn.to_le_bytes());
            let mut flags = u8::from(record.is_directory);
            if record.modified_unix_ms.is_some() {
                flags |= Self::RECORD_FLAG_HAS_MODIFIED_UNIX_MS;
            }
            if record.size_bytes.is_some() {
                flags |= Self::RECORD_FLAG_HAS_SIZE_BYTES;
            }
            bytes.push(flags);
            if let Some(modified_unix_ms) = record.modified_unix_ms {
                bytes.extend_from_slice(&modified_unix_ms.to_le_bytes());
            }
            if let Some(size_bytes) = record.size_bytes {
                bytes.extend_from_slice(&size_bytes.to_le_bytes());
            }
            bytes.extend_from_slice(&u64::try_from(record.links.len())?.to_le_bytes());
            let mut links = record.links.iter().collect::<Vec<_>>();
            links.sort_unstable_by(|left, right| {
                left.parent_frn
                    .cmp(&right.parent_frn)
                    .then_with(|| left.name.cmp(&right.name))
                    .then_with(|| left.is_deleted.cmp(&right.is_deleted))
            });
            for link in links {
                bytes.extend_from_slice(&link.parent_frn.to_le_bytes());
                bytes.push(u8::from(link.is_deleted));
                bytes.extend_from_slice(&u32::try_from(link.name.len())?.to_le_bytes());
                bytes.extend_from_slice(link.name.as_bytes());
            }
            if index.is_multiple_of(8_192) {
                let now = Instant::now();
                if now.duration_since(last_report) >= Duration::from_millis(60) {
                    last_report = now;
                    on_progress(u64::try_from(index + 1).unwrap_or(total), total);
                }
            }
        }
        on_progress(total, total);
        Ok(())
    }

    fn read_records(
        bytes: &[u8],
        cursor: &mut usize,
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<FxHashMap<u64, IndexedFileRecord>> {
        let record_count = usize::try_from(u64::from_le_bytes(Self::read_array(bytes, cursor)?))?;
        eyre::ensure!(
            record_count <= bytes.len().saturating_sub(*cursor) / Self::RECORD_PREFIX_LEN,
            "Persisted index record count exceeds remaining payload"
        );
        let mut records = FxHashMap::default();
        for _ in 0..record_count {
            if let Some(cancel) = cancel {
                cancel.bail_if_cancelled()?;
            }
            let frn = u64::from_le_bytes(Self::read_array(bytes, cursor)?);
            let flags = Self::read_array::<1>(bytes, cursor)?[0];
            eyre::ensure!(
                flags & !Self::RECORD_FLAGS_MASK == 0,
                "Invalid indexed file record flags {flags}"
            );
            let is_directory = flags & Self::RECORD_FLAG_DIRECTORY != 0;
            let modified_unix_ms = if flags & Self::RECORD_FLAG_HAS_MODIFIED_UNIX_MS != 0 {
                Some(i64::from_le_bytes(Self::read_array(bytes, cursor)?))
            } else {
                None
            };
            let size_bytes = if flags & Self::RECORD_FLAG_HAS_SIZE_BYTES != 0 {
                Some(u64::from_le_bytes(Self::read_array(bytes, cursor)?))
            } else {
                None
            };
            let link_count = usize::try_from(u64::from_le_bytes(Self::read_array(bytes, cursor)?))?;
            eyre::ensure!(
                link_count <= bytes.len().saturating_sub(*cursor) / Self::LINK_PREFIX_LEN,
                "Persisted index link count exceeds remaining payload"
            );
            let mut links = Vec::new();
            for link_index in 0..link_count {
                if link_index.is_multiple_of(256)
                    && let Some(cancel) = cancel
                {
                    cancel.bail_if_cancelled()?;
                }
                let parent_frn = u64::from_le_bytes(Self::read_array(bytes, cursor)?);
                let flags = Self::read_array::<1>(bytes, cursor)?[0];
                eyre::ensure!(flags <= 1, "Invalid indexed file link flags {flags}");
                let name_len =
                    usize::try_from(u32::from_le_bytes(Self::read_array(bytes, cursor)?))?;
                let name = std::str::from_utf8(Self::read_bytes(bytes, cursor, name_len)?)
                    .wrap_err("Invalid UTF-8 in indexed file link name")?
                    .to_owned();
                links.push(IndexedFileLink {
                    parent_frn,
                    name,
                    is_deleted: flags != 0,
                });
            }
            links.sort_unstable_by(|left, right| {
                left.parent_frn
                    .cmp(&right.parent_frn)
                    .then_with(|| left.name.cmp(&right.name))
                    .then_with(|| left.is_deleted.cmp(&right.is_deleted))
            });
            let record = IndexedFileRecord {
                is_directory,
                modified_unix_ms,
                size_bytes,
                links,
            };
            match cancel {
                Some(cancel) => record.validate_with_cancel(cancel)?,
                None => record.validate()?,
            }
            eyre::ensure!(
                records.insert(frn, record).is_none(),
                "Duplicate indexed file record identity {frn}"
            );
        }
        Ok(records)
    }

    fn read_bytes<'a>(
        bytes: &'a [u8],
        cursor: &mut usize,
        length: usize,
    ) -> eyre::Result<&'a [u8]> {
        let end = cursor
            .checked_add(length)
            .ok_or_else(|| eyre::eyre!("Persisted index state length overflow"))?;
        let value = bytes
            .get(*cursor..end)
            .ok_or_else(|| eyre::eyre!("Truncated persisted index state payload"))?;
        *cursor = end;
        Ok(value)
    }

    fn read_array<const N: usize>(bytes: &[u8], cursor: &mut usize) -> eyre::Result<[u8; N]> {
        Self::read_bytes(bytes, cursor, N)?
            .try_into()
            .wrap_err("Invalid persisted index state field length")
    }
}

#[cfg(test)]
mod tests;
