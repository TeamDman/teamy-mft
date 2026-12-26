use super::ParsedSearchIndex;
use super::SEARCH_INDEX_TERMINAL_LEN;
use super::SearchIndexBytes;
use super::SearchIndexPathRowView;
use super::TERMINAL_FLAG_DELETED;
use super::TERMINAL_FLAG_HAS_FRN;
use super::TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS;
use super::TERMINAL_FLAG_HAS_SIZE_BYTES;

/// Iterate terminal paths without materializing the entire index.
#[derive(Debug, Clone)]
pub struct SearchIndexRowIter<'a> {
    pub(super) parsed: ParsedSearchIndex<'a>,
    pub(super) next_terminal_offset: usize,
    pub(super) remaining_rows: usize,
    pub(super) row_index: usize,
}

impl<'a> Iterator for SearchIndexRowIter<'a> {
    type Item = eyre::Result<SearchIndexPathRowView<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining_rows == 0 {
            return None;
        }

        let row_index = self.row_index;
        self.row_index += 1;
        self.remaining_rows -= 1;

        if self.parsed.bytes.len() < self.next_terminal_offset + SEARCH_INDEX_TERMINAL_LEN {
            return Some(Err(eyre::eyre!(
                "Corrupt search index: truncated terminal row at row {}",
                row_index
            )));
        }

        let offset = self.next_terminal_offset;
        let terminal_node_index = SearchIndexBytes::read_u32_at(self.parsed.bytes, offset);
        let flags = self.parsed.bytes[offset + 4];
        let has_deleted_entries = flags & TERMINAL_FLAG_DELETED != 0;
        let frn = (flags & TERMINAL_FLAG_HAS_FRN != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.parsed.bytes, offset + 5));
        let modified_unix_ms = (flags & TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS != 0)
            .then(|| SearchIndexBytes::read_i64_at(self.parsed.bytes, offset + 13));
        let size_bytes = (flags & TERMINAL_FLAG_HAS_SIZE_BYTES != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.parsed.bytes, offset + 21));
        self.next_terminal_offset += SEARCH_INDEX_TERMINAL_LEN;

        Some(Ok(SearchIndexPathRowView {
            parsed: self.parsed.clone(),
            terminal_node_index,
            has_deleted_entries,
            frn,
            modified_unix_ms,
            size_bytes,
        }))
    }
}
