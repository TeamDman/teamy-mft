use crate::query::Pathlike;

/// A path resolved through the indexed file/parent graph, without filesystem access.
///
/// A projection is live only when every link from the root is live. When several
/// identities resolve to the same path, any live projection wins over deleted history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedIndexPath {
    /// Absolute drive-rooted path assembled from recorded filename components.
    pub path: Pathlike,
    /// Whether at least one complete live link chain owns this path in the graph.
    pub is_live: bool,
    /// Full NTFS file reference number (48-bit record number + 16-bit sequence).
    pub frn: u64,
    /// Last data-modification time in Unix milliseconds, if recorded.
    pub modified_unix_ms: Option<i64>,
    /// Logical byte size for files (`None` for directories or when unknown).
    pub size_bytes: Option<u64>,
}
