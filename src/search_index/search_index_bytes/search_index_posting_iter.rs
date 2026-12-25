use super::SEARCH_INDEX_POSTING_ROW_LEN;
use super::SearchIndexBytes;

/// Read row or segment identifiers from one contiguous posting list.
#[derive(Debug, Clone)]
pub struct SearchIndexPostingIter<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) next_offset: usize,
    pub(super) remaining_rows: usize,
}

impl SearchIndexPostingIter<'_> {
    #[must_use]
    pub fn remaining_len(&self) -> usize {
        self.remaining_rows
    }
}

impl Iterator for SearchIndexPostingIter<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining_rows == 0 {
            return None;
        }

        let row_id = SearchIndexBytes::read_u32_at(self.bytes, self.next_offset);
        self.next_offset += SEARCH_INDEX_POSTING_ROW_LEN;
        self.remaining_rows -= 1;
        Some(row_id)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining_rows, Some(self.remaining_rows))
    }
}

impl ExactSizeIterator for SearchIndexPostingIter<'_> {}
