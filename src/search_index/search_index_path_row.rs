use crate::query::Pathlike;

/// One resolved query path, its deletion state, and optional NTFS file metadata.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SearchIndexPathRow {
    /// Absolute path, preserving the original filename spelling.
    pub path: Pathlike,
    /// False when any live file identity owns this path; true for a tombstone.
    pub has_deleted_entries: bool,
    /// Full NTFS file reference number (48-bit record number + 16-bit sequence), if known.
    pub frn: Option<u64>,
    /// Last data-modification time in Unix milliseconds, if known.
    pub modified_unix_ms: Option<i64>,
    /// Logical byte size for files (`None` for directories or when unknown).
    pub size_bytes: Option<u64>,
}
