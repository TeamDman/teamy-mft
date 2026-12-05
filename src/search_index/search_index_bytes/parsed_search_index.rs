use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_NODE_LEN;
use super::SEARCH_INDEX_POSTING_RANGE_LEN;
use super::SEARCH_INDEX_POSTING_ROW_LEN;
use super::SEARCH_INDEX_TERMINAL_LEN;
use super::SEARCH_INDEX_TRIGRAM_LEN;
use super::SearchIndexBytes;
use super::SearchIndexExtensionSuffixView;
use super::SearchIndexPathRowView;
use super::SearchIndexPathSegmentView;
use super::SearchIndexPostingIter;
use super::SearchIndexRowIter;
use eyre::ContextCompat;
use eyre::bail;
use std::sync::Arc;
use zerotrie::ZeroTriePerfectHash;

/// Borrowed query tables with shared segment metadata; cloning keeps the same backing bytes.
#[derive(Debug, Clone)]
pub struct ParsedSearchIndex<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) trie_bytes: &'a [u8],
    pub(super) segments: Arc<[SearchIndexPathSegmentView<'a>]>,
    pub(super) extension_suffixes: Arc<[SearchIndexExtensionSuffixView<'a>]>,
    pub(super) trigrams: Arc<[[u8; SEARCH_INDEX_TRIGRAM_LEN]]>,
    pub(super) path_node_offset: usize,
    pub(super) terminal_offset: usize,
    pub(super) terminal_count: usize,
    pub(super) posting_range_offset: usize,
    pub(super) posting_row_id_offset: usize,
    pub(super) posting_row_id_count: usize,
    pub(super) extension_posting_range_offset: usize,
    pub(super) extension_posting_row_id_offset: usize,
    pub(super) extension_posting_row_id_count: usize,
    pub(super) trigram_posting_range_offset: usize,
    pub(super) trigram_posting_segment_id_offset: usize,
    pub(super) trigram_posting_segment_id_count: usize,
}

impl<'a> ParsedSearchIndex<'a> {
    #[must_use]
    pub fn trie(&self) -> &'a ZeroTriePerfectHash<[u8]> {
        ZeroTriePerfectHash::from_bytes(self.trie_bytes)
    }

    #[must_use]
    pub fn segments(&self) -> &[SearchIndexPathSegmentView<'a>] {
        &self.segments
    }

    /// # Errors
    ///
    /// Returns an error if `segment_id` is out of bounds.
    pub fn segment(&self, segment_id: u32) -> eyre::Result<SearchIndexPathSegmentView<'a>> {
        let segment_id = segment_id as usize;
        self.segments.get(segment_id).copied().wrap_err_with(|| {
            format!(
                "Corrupt search index: requested segment {} but index contains {} segments",
                segment_id,
                self.segments.len()
            )
        })
    }

    #[must_use]
    pub fn row_count(&self) -> usize {
        self.terminal_count
    }

    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_matches_normalized_path_components(
        &self,
        row_index: u32,
        normalized_components: &[String],
        include_descendants: bool,
    ) -> eyre::Result<bool> {
        if normalized_components.is_empty() {
            return Ok(true);
        }

        let terminal_node_index = self.row_terminal_node_index(row_index as usize)?;
        Ok(self.node_matches_normalized_path_components(
            terminal_node_index,
            normalized_components,
            include_descendants,
        ))
    }

    #[must_use]
    pub fn row_views(&self) -> SearchIndexRowIter<'a> {
        SearchIndexRowIter {
            parsed: self.clone(),
            next_terminal_offset: self.terminal_offset,
            remaining_rows: self.terminal_count,
            row_index: 0,
        }
    }

    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_view(&self, row_index: usize) -> eyre::Result<SearchIndexPathRowView<'a>> {
        if row_index >= self.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.terminal_count
            );
        }

        let terminal_offset = self.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
        let terminal_node_index = SearchIndexBytes::read_u32_at(self.bytes, terminal_offset);
        let has_deleted_entries = self.bytes[terminal_offset + 4] != 0;

        Ok(SearchIndexPathRowView {
            parsed: self.clone(),
            terminal_node_index,
            has_deleted_entries,
        })
    }

    /// # Errors
    ///
    /// Returns an error if `segment_id` is out of bounds.
    pub fn postings(&self, segment_id: u32) -> eyre::Result<SearchIndexPostingIter<'a>> {
        let segment_id = segment_id as usize;
        if segment_id >= self.segments.len() {
            bail!(
                "Corrupt search index: requested segment {} but index contains {} segments",
                segment_id,
                self.segments.len()
            );
        }

        self.posting_iter(
            self.posting_range_offset,
            self.posting_row_id_offset,
            self.posting_row_id_count,
            segment_id,
            "segment",
        )
    }

    /// # Errors
    ///
    /// Returns an error if the extension posting range is malformed.
    pub fn extension_postings(
        &self,
        normalized_suffix: &str,
    ) -> eyre::Result<Option<SearchIndexPostingIter<'a>>> {
        let Ok(extension_index) = self
            .extension_suffixes
            .binary_search_by_key(&normalized_suffix, |entry| entry.normalized_suffix)
        else {
            return Ok(None);
        };

        Ok(Some(self.posting_iter(
            self.extension_posting_range_offset,
            self.extension_posting_row_id_offset,
            self.extension_posting_row_id_count,
            extension_index,
            "extension suffix",
        )?))
    }

    /// # Errors
    ///
    /// Returns an error if the trigram posting range is malformed.
    pub fn trigram_postings(
        &self,
        trigram: [u8; SEARCH_INDEX_TRIGRAM_LEN],
    ) -> eyre::Result<Option<SearchIndexPostingIter<'a>>> {
        let Ok(trigram_index) = self.trigrams.binary_search(&trigram) else {
            return Ok(None);
        };

        Ok(Some(self.posting_iter(
            self.trigram_posting_range_offset,
            self.trigram_posting_segment_id_offset,
            self.trigram_posting_segment_id_count,
            trigram_index,
            "trigram",
        )?))
    }

    fn posting_iter(
        &self,
        range_table_offset: usize,
        posting_row_id_offset: usize,
        posting_row_id_count: usize,
        entry_index: usize,
        entry_kind: &str,
    ) -> eyre::Result<SearchIndexPostingIter<'a>> {
        let range_offset = range_table_offset + entry_index * SEARCH_INDEX_POSTING_RANGE_LEN;
        let posting_start = SearchIndexBytes::read_u32_at(self.bytes, range_offset) as usize;
        let posting_len = SearchIndexBytes::read_u32_at(self.bytes, range_offset + 4) as usize;
        let posting_end = posting_start + posting_len;
        if posting_end > posting_row_id_count {
            bail!(
                "Corrupt search index: {} {} posting range {}..{} exceeds posting table length {}",
                entry_kind,
                entry_index,
                posting_start,
                posting_end,
                posting_row_id_count
            );
        }

        Ok(SearchIndexPostingIter {
            bytes: self.bytes,
            next_offset: posting_row_id_offset + posting_start * SEARCH_INDEX_POSTING_ROW_LEN,
            remaining_rows: posting_len,
        })
    }

    pub(super) fn node_segment(&self, node_index: u32) -> SearchIndexPathSegmentView<'a> {
        let node_offset = self.path_node_offset + node_index as usize * SEARCH_INDEX_NODE_LEN;
        let segment_id = SearchIndexBytes::read_u32_at(self.bytes, node_offset) as usize;
        self.segments[segment_id]
    }

    pub(super) fn node_parent(&self, node_index: u32) -> Option<u32> {
        let node_offset = self.path_node_offset + node_index as usize * SEARCH_INDEX_NODE_LEN;
        let parent = SearchIndexBytes::read_u32_at(self.bytes, node_offset + 4);
        (parent != NO_PARENT_NODE).then_some(parent)
    }

    fn row_terminal_node_index(&self, row_index: usize) -> eyre::Result<u32> {
        if row_index >= self.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.terminal_count
            );
        }

        let terminal_offset = self.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
        Ok(SearchIndexBytes::read_u32_at(self.bytes, terminal_offset))
    }

    fn node_depth(&self, mut node_index: u32) -> usize {
        let mut depth = 1;
        while let Some(parent) = self.node_parent(node_index) {
            depth += 1;
            node_index = parent;
        }
        depth
    }

    fn node_matches_normalized_path_components(
        &self,
        terminal_node_index: u32,
        normalized_components: &[String],
        include_descendants: bool,
    ) -> bool {
        let row_depth = self.node_depth(terminal_node_index);
        let scope_depth = normalized_components.len();
        if row_depth < scope_depth || (!include_descendants && row_depth != scope_depth) {
            return false;
        }

        let mut node_index = terminal_node_index;
        for _ in 0..row_depth - scope_depth {
            let Some(parent) = self.node_parent(node_index) else {
                return false;
            };
            node_index = parent;
        }

        for expected_component in normalized_components.iter().rev() {
            if self.node_segment(node_index).normalized != expected_component.as_str() {
                return false;
            }
            if let Some(parent) = self.node_parent(node_index) {
                node_index = parent;
            }
        }

        true
    }
}
