use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedJournalCursor;
use uuid::Uuid;

/// Identity graph stored beside the query rows when a full index is built.
///
/// Daemon startup reconstructs graph lookups from this state without rereading the
/// raw MFT. The replay cursor is captured before MFT acquisition, so replay can
/// overlap changes already visible in the snapshot without skipping later ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDriveSnapshot {
    /// Fresh identity for this base build; overlays must refer to this generation.
    pub generation: Uuid,
    /// Conservative replay starting point, or `None` for a query-only snapshot
    /// whose volume/journal identity was unavailable during acquisition.
    pub journal: Option<IndexedJournalCursor>,
    /// File identities and links from the snapshot, including deleted records.
    pub graph: IndexedDriveGraph,
}
