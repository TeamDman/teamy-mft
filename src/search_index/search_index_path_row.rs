use crate::query::Pathlike;

/// One resolved query path and whether only deleted file identities currently own it.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SearchIndexPathRow {
    /// Absolute path, preserving the original filename spelling.
    pub path: Pathlike,
    /// False when any live file identity owns this path; true for a tombstone.
    pub has_deleted_entries: bool,
}
