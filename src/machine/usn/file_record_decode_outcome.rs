use crate::search_index::IndexedFileRecord;

/// Classified result of decoding one `FSCTL_GET_NTFS_FILE_RECORD` response buffer.
#[derive(Debug)]
pub(super) enum FileRecordDecodeOutcome {
    /// The requested file reference no longer occupies this MFT slot (unallocated,
    /// zeroed, downward-enumerated to an earlier ordinal, or reused with a new sequence).
    NotFoundOrReused,
    /// Valid record whose USA fixups were either cleanly applied or cleanly already restored.
    Decoded(IndexedFileRecord),
    /// In-memory cached record from `ntfs.sys` whose header USA is stale (unflushed dirty
    /// cache page) while its in-place attributes and links pass full structural validation.
    DirtyCachedCandidate {
        record: IndexedFileRecord,
        raw_record: Vec<u8>,
        lsn: u64,
    },
    /// Potentially transient read/decode failure (torn concurrent update, `BAAD`, truncated
    /// or malformed attributes) that should be retried before failing.
    RetryableError(eyre::Report),
    /// Deterministic unsupported record contract on a verified, intact record matching the
    /// requested FRN (for example, external `FILE_NAME` or nonresident `ATTRIBUTE_LIST`).
    FatalError(eyre::Report),
}
