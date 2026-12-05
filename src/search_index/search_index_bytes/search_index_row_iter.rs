use super::ParsedSearchIndex;
use super::SEARCH_INDEX_TERMINAL_LEN;
use super::SearchIndexBytes;
use super::SearchIndexPathRowView;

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

        let terminal_node_index =
            SearchIndexBytes::read_u32_at(self.parsed.bytes, self.next_terminal_offset);
        let has_deleted_entries = self.parsed.bytes[self.next_terminal_offset + 4] != 0;
        self.next_terminal_offset += SEARCH_INDEX_TERMINAL_LEN;

        Some(Ok(SearchIndexPathRowView {
            parsed: self.parsed.clone(),
            terminal_node_index,
            has_deleted_entries,
        }))
    }
}
