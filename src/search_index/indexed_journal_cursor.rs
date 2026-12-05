use crate::search_index::IndexStateIdentity;
use crate::search_index::index_state_identity::INDEX_STATE_IDENTITY_LEN;

/// Volume identity and the journal position from which replay must continue.
///
/// A USN is a byte position in a journal, not an event count. Full snapshots retain
/// the position captured before MFT acquisition; overlays advance it only after
/// applying a batch. Native path corrections do not advance it. Before replay,
/// the caller must check volume/journal identity and retained-history bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexedJournalCursor {
    /// Serial number of the formatted volume, independent of its current drive letter.
    pub volume_serial_number: u32,
    /// Journal instance whose offsets this cursor refers to; recreation changes it.
    pub journal_id: u64,
    /// First journal byte position still needing replay; an event at this position
    /// has not yet been consumed by the journal reader.
    pub next_usn: u64,
}

impl IndexedJournalCursor {
    /// Serialized field width, excluding the optional-cursor presence byte.
    pub(super) const ENCODED_LEN: usize = size_of::<u32>() + size_of::<u64>() + size_of::<u64>();

    /// Decode just the cursor prefix, without allocating the file identity graph.
    ///
    /// # Errors
    ///
    /// Returns an error for a malformed state prefix or truncated journal fields.
    pub fn decode_state_prefix(bytes: &[u8]) -> eyre::Result<Option<Self>> {
        IndexStateIdentity::decode(bytes)?;
        let presence = *bytes
            .get(INDEX_STATE_IDENTITY_LEN)
            .ok_or_else(|| eyre::eyre!("Truncated persisted journal presence flag"))?;
        match presence {
            0 => Ok(None),
            1 => {
                let fields_start = INDEX_STATE_IDENTITY_LEN + size_of::<u8>();
                let serial_end = size_of::<u32>();
                let journal_end = serial_end + size_of::<u64>();
                let fields = bytes
                    .get(fields_start..fields_start + Self::ENCODED_LEN)
                    .ok_or_else(|| eyre::eyre!("Truncated persisted journal fields"))?;
                Ok(Some(Self {
                    volume_serial_number: u32::from_le_bytes(fields[..serial_end].try_into()?),
                    journal_id: u64::from_le_bytes(fields[serial_end..journal_end].try_into()?),
                    next_usn: u64::from_le_bytes(fields[journal_end..].try_into()?),
                }))
            }
            flag => Err(eyre::eyre!(
                "Invalid persisted journal presence flag {flag}"
            )),
        }
    }
}
