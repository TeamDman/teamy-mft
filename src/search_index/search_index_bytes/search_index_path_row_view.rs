use super::ParsedSearchIndex;
use super::SearchIndexPathSegmentIter;
use crate::query::Pathlike;
use crate::search_index::SearchIndexPathRow;

/// A terminal path, its deletion state, and optional NTFS file metadata,
/// reconstructed from the shared parent table.
#[derive(Debug, Clone)]
pub struct SearchIndexPathRowView<'a> {
    pub(super) parsed: ParsedSearchIndex<'a>,
    pub(super) terminal_node_index: u32,
    pub has_deleted_entries: bool,
    pub frn: Option<u64>,
    pub modified_unix_ms: Option<i64>,
    pub size_bytes: Option<u64>,
}

impl SearchIndexPathRowView<'_> {
    #[must_use]
    pub fn path(&self) -> Pathlike {
        let mut segments = self.segment_views().collect::<Vec<_>>();
        segments.reverse();

        let path_len = segments
            .iter()
            .map(|segment| segment.display_bytes.len())
            .sum::<usize>()
            + segments.len().saturating_sub(1);
        let mut path = String::with_capacity(path_len);
        for (index, segment) in segments.into_iter().enumerate() {
            if index > 0 {
                path.push('\\');
            }
            path.push_str(&segment.display_lossy());
        }
        Pathlike::from(path)
    }

    #[must_use]
    pub fn segment_views(&self) -> SearchIndexPathSegmentIter<'_> {
        SearchIndexPathSegmentIter {
            parsed: self.parsed.clone(),
            next_node_index: Some(self.terminal_node_index),
        }
    }

    #[must_use]
    pub fn to_owned(self) -> SearchIndexPathRow {
        SearchIndexPathRow {
            path: self.path(),
            has_deleted_entries: self.has_deleted_entries,
            frn: self.frn,
            modified_unix_ms: self.modified_unix_ms,
            size_bytes: self.size_bytes,
        }
    }
}
