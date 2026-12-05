use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use rustc_hash::FxHashMap;
use uuid::Uuid;

/// Cumulative identity changes since one published base snapshot.
///
/// Each map entry replaces the corresponding base record's current links, while
/// retaining historical deleted names. An absent entry leaves the base unchanged;
/// deletion is represented by deleted links, not by removing a map entry.
/// The delta, its cursor and the overlay's path rows are published in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDriveDelta {
    /// Generation of the base this delta extends. A different base must ignore it.
    pub base_generation: Uuid,
    /// Next unread journal position after the applied replay batch. Manual path
    /// corrections preserve this cursor rather than claiming journal catch-up.
    /// `None` keeps the overlay queryable but cannot support live replay.
    pub journal: Option<IndexedJournalCursor>,
    /// Complete replacement records keyed by full file reference, including sequence.
    pub records: FxHashMap<u64, IndexedFileRecord>,
}
