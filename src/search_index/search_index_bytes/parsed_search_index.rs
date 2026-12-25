use super::CachedSearchIndexLayout;
use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_NODE_LEN;
use super::SEARCH_INDEX_POSTING_RANGE_LEN;
use super::SEARCH_INDEX_POSTING_ROW_LEN;
use super::SEARCH_INDEX_TERMINAL_LEN;
use super::SEARCH_INDEX_TRIGRAM_LEN;
use super::SearchIndexBytes;
use super::SearchIndexPathRowView;
use super::SearchIndexPathSegmentView;
use super::SearchIndexPostingIter;
use super::SearchIndexRowIter;
use eyre::bail;
use zerotrie::ZeroTriePerfectHash;

/// Borrowed query tables backed by a reusable [`CachedSearchIndexLayout`].
#[derive(Debug, Clone)]
pub struct ParsedSearchIndex<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) layout: CachedSearchIndexLayout,
}

impl<'a> ParsedSearchIndex<'a> {
    /// Bind an already-parsed [`CachedSearchIndexLayout`] to its underlying mapped bytes in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `bytes.len()` does not match the length validated when `layout` was built.
    pub fn from_cached_layout(
        bytes: &'a [u8],
        layout: CachedSearchIndexLayout,
    ) -> eyre::Result<Self> {
        eyre::ensure!(
            bytes.len() == layout.expected_bytes_len,
            "Cached search index layout expected {} bytes, got {}",
            layout.expected_bytes_len,
            bytes.len()
        );
        Ok(Self { bytes, layout })
    }

    #[must_use]
    pub fn cached_layout(&self) -> &CachedSearchIndexLayout {
        &self.layout
    }

    #[must_use]
    pub fn trie(&self) -> &'a ZeroTriePerfectHash<[u8]> {
        ZeroTriePerfectHash::from_bytes(
            &self.bytes[self.layout.trie_start..self.layout.trie_start + self.layout.trie_len],
        )
    }

    #[must_use]
    pub fn bracketed_token_trie(&self) -> &'a ZeroTriePerfectHash<[u8]> {
        ZeroTriePerfectHash::from_bytes(
            &self.bytes[self.layout.bracketed_token_trie_start
                ..self.layout.bracketed_token_trie_start + self.layout.bracketed_token_trie_len],
        )
    }

    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.layout.segment_spans.len()
    }

    pub fn segment_views(
        &self,
    ) -> impl ExactSizeIterator<Item = SearchIndexPathSegmentView<'a>> + '_ {
        self.layout
            .segment_spans
            .iter()
            .map(|span| span.view(self.bytes))
    }

    /// # Errors
    ///
    /// Returns an error if `segment_id` is out of bounds.
    pub fn segment(&self, segment_id: u32) -> eyre::Result<SearchIndexPathSegmentView<'a>> {
        let segment_index = segment_id as usize;
        let Some(span) = self.layout.segment_spans.get(segment_index).copied() else {
            bail!(
                "Corrupt search index: requested segment {} but index contains {} segments",
                segment_index,
                self.layout.segment_spans.len()
            );
        };
        Ok(span.view(self.bytes))
    }

    /// O(1) trie lookup returning every `segment_id` sharing `normalized` (all display casing variants).
    ///
    /// # Errors
    ///
    /// Returns an error if the normalized-segment posting table is malformed.
    pub fn segment_ids_for_normalized(
        &self,
        normalized: &str,
    ) -> eyre::Result<Option<SearchIndexPostingIter<'a>>> {
        let Some(group_index) = self.trie().get(normalized.as_bytes()) else {
            return Ok(None);
        };
        if group_index >= self.layout.normalized_segment_count {
            bail!(
                "Corrupt search index: normalized segment group {} exceeds count {}",
                group_index,
                self.layout.normalized_segment_count
            );
        }
        Ok(Some(self.posting_iter(
            self.layout.normalized_segment_range_offset,
            self.layout.normalized_segment_id_offset,
            self.layout.normalized_segment_id_count,
            group_index,
            "normalized segment",
        )?))
    }

    /// O(1) trie lookup returning every row whose terminal filename embeds `[<token>]`
    /// (or a platform-prefixed `[<prefix>_<token>]` / `[<prefix>-<token>]`).
    ///
    /// # Errors
    ///
    /// Returns an error if the bracketed-token posting table is malformed.
    pub fn bracketed_token_postings(
        &self,
        normalized_token: &str,
    ) -> eyre::Result<Option<SearchIndexPostingIter<'a>>> {
        let Some(token_index) = self.bracketed_token_trie().get(normalized_token.as_bytes()) else {
            return Ok(None);
        };
        if token_index >= self.layout.bracketed_token_count {
            bail!(
                "Corrupt search index: bracketed token index {} exceeds count {}",
                token_index,
                self.layout.bracketed_token_count
            );
        }
        Ok(Some(self.posting_iter(
            self.layout.bracketed_token_posting_range_offset,
            self.layout.bracketed_token_posting_row_id_offset,
            self.layout.bracketed_token_posting_row_id_count,
            token_index,
            "bracketed token",
        )?))
    }

    #[must_use]
    pub fn row_count(&self) -> usize {
        self.layout.terminal_count
    }

    /// Return the `segment_id` of a row's terminal filename/directory component in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_terminal_segment_id(&self, row_index: u32) -> eyre::Result<u32> {
        let terminal_node_index = self.row_terminal_node_index(row_index as usize)?;
        let node_offset =
            self.layout.path_node_offset + terminal_node_index as usize * SEARCH_INDEX_NODE_LEN;
        Ok(SearchIndexBytes::read_u32_at(self.bytes, node_offset))
    }

    /// Return the terminal segment view of `row_index` in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_terminal_segment(
        &self,
        row_index: u32,
    ) -> eyre::Result<SearchIndexPathSegmentView<'a>> {
        let segment_id = self.row_terminal_segment_id(row_index)?;
        self.segment(segment_id)
    }

    /// Return whether `row_index` is marked deleted in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_has_deleted_entries(&self, row_index: u32) -> eyre::Result<bool> {
        let row_index = row_index as usize;
        if row_index >= self.layout.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.layout.terminal_count
            );
        }
        let terminal_offset = self.layout.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
        Ok(self.bytes[terminal_offset + 4] != 0)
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
            next_terminal_offset: self.layout.terminal_offset,
            remaining_rows: self.layout.terminal_count,
            row_index: 0,
        }
    }

    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_view(&self, row_index: usize) -> eyre::Result<SearchIndexPathRowView<'a>> {
        if row_index >= self.layout.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.layout.terminal_count
            );
        }

        let terminal_offset = self.layout.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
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
        if segment_id >= self.layout.segment_spans.len() {
            bail!(
                "Corrupt search index: requested segment {} but index contains {} segments",
                segment_id,
                self.layout.segment_spans.len()
            );
        }

        self.posting_iter(
            self.layout.posting_range_offset,
            self.layout.posting_row_id_offset,
            self.layout.posting_row_id_count,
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
            .layout
            .extension_spans
            .binary_search_by_key(&normalized_suffix, |span| {
                span.view(self.bytes).normalized_suffix
            })
        else {
            return Ok(None);
        };

        Ok(Some(self.posting_iter(
            self.layout.extension_posting_range_offset,
            self.layout.extension_posting_row_id_offset,
            self.layout.extension_posting_row_id_count,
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
        let Ok(trigram_index) = self.layout.trigrams.binary_search(&trigram) else {
            return Ok(None);
        };

        Ok(Some(self.trigram_postings_by_index(trigram_index)?))
    }

    /// Look up a trigram's table index and posting list length in O(log T) without decoding IDs.
    ///
    /// # Errors
    ///
    /// Returns an error if the trigram posting range is malformed.
    pub fn trigram_posting_meta(
        &self,
        trigram: [u8; SEARCH_INDEX_TRIGRAM_LEN],
    ) -> eyre::Result<Option<(usize, usize)>> {
        let Ok(trigram_index) = self.layout.trigrams.binary_search(&trigram) else {
            return Ok(None);
        };
        let range_offset = self.layout.trigram_posting_range_offset
            + trigram_index * SEARCH_INDEX_POSTING_RANGE_LEN;
        let posting_start = SearchIndexBytes::read_u32_at(self.bytes, range_offset) as usize;
        let posting_len = SearchIndexBytes::read_u32_at(self.bytes, range_offset + 4) as usize;
        let posting_end = posting_start + posting_len;
        if posting_end > self.layout.trigram_posting_segment_id_count {
            bail!(
                "Corrupt search index: trigram {} posting range {}..{} exceeds posting table length {}",
                trigram_index,
                posting_start,
                posting_end,
                self.layout.trigram_posting_segment_id_count
            );
        }
        Ok(Some((trigram_index, posting_len)))
    }

    /// # Errors
    ///
    /// Returns an error if `trigram_index` has a malformed posting range.
    pub fn trigram_postings_by_index(
        &self,
        trigram_index: usize,
    ) -> eyre::Result<SearchIndexPostingIter<'a>> {
        self.posting_iter(
            self.layout.trigram_posting_range_offset,
            self.layout.trigram_posting_segment_id_offset,
            self.layout.trigram_posting_segment_id_count,
            trigram_index,
            "trigram",
        )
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
        let node_offset =
            self.layout.path_node_offset + node_index as usize * SEARCH_INDEX_NODE_LEN;
        let segment_id = SearchIndexBytes::read_u32_at(self.bytes, node_offset) as usize;
        self.layout.segment_spans[segment_id].view(self.bytes)
    }

    pub(super) fn node_parent(&self, node_index: u32) -> Option<u32> {
        let node_offset =
            self.layout.path_node_offset + node_index as usize * SEARCH_INDEX_NODE_LEN;
        let parent = SearchIndexBytes::read_u32_at(self.bytes, node_offset + 4);
        (parent != NO_PARENT_NODE).then_some(parent)
    }

    fn row_terminal_node_index(&self, row_index: usize) -> eyre::Result<u32> {
        if row_index >= self.layout.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.layout.terminal_count
            );
        }

        let terminal_offset = self.layout.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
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
