use super::CachedSearchIndexLayout;
use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_FRN_ENTRY_LEN;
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
use super::TERMINAL_FLAG_DELETED;
use super::TERMINAL_FLAG_HAS_FRN;
use super::TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS;
use super::TERMINAL_FLAG_HAS_SIZE_BYTES;
use crate::query::Pathlike;
use eyre::bail;
use rustc_hash::FxHashSet;
use teamy_cancellation::CancellationScope;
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
        let terminal_offset = self.terminal_row_offset(row_index as usize)?;
        Ok(self.bytes[terminal_offset + 4] & TERMINAL_FLAG_DELETED != 0)
    }

    /// Return the stored NTFS file reference number for `row_index` in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_frn(&self, row_index: u32) -> eyre::Result<Option<u64>> {
        let terminal_offset = self.terminal_row_offset(row_index as usize)?;
        let flags = self.bytes[terminal_offset + 4];
        Ok((flags & TERMINAL_FLAG_HAS_FRN != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.bytes, terminal_offset + 5)))
    }

    /// Return the stored modification timestamp (Unix milliseconds) for `row_index` in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_modified_unix_ms(&self, row_index: u32) -> eyre::Result<Option<i64>> {
        let terminal_offset = self.terminal_row_offset(row_index as usize)?;
        let flags = self.bytes[terminal_offset + 4];
        Ok((flags & TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS != 0)
            .then(|| SearchIndexBytes::read_i64_at(self.bytes, terminal_offset + 13)))
    }

    /// Return the stored logical file byte size for `row_index` in O(1).
    ///
    /// # Errors
    ///
    /// Returns an error if `row_index` is out of bounds.
    pub fn row_size_bytes(&self, row_index: u32) -> eyre::Result<Option<u64>> {
        let terminal_offset = self.terminal_row_offset(row_index as usize)?;
        let flags = self.bytes[terminal_offset + 4];
        Ok((flags & TERMINAL_FLAG_HAS_SIZE_BYTES != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.bytes, terminal_offset + 21)))
    }

    /// Resolve all terminal row indices carrying `frn` in O(log N) via binary search over
    /// the sorted v10 FRN table. Multiple rows are returned for hard-linked files.
    #[must_use]
    pub fn row_indices_for_frn(&self, frn: u64) -> Vec<u32> {
        let count = self.layout.frn_entry_count;
        if count == 0 {
            return Vec::new();
        }
        let table_offset = self.layout.frn_index_offset;
        let mut low = 0_usize;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            let entry_offset = table_offset + mid * SEARCH_INDEX_FRN_ENTRY_LEN;
            let entry_frn = SearchIndexBytes::read_u64_at(self.bytes, entry_offset);
            if entry_frn < frn {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let mut rows = Vec::new();
        let mut idx = low;
        while idx < count {
            let entry_offset = table_offset + idx * SEARCH_INDEX_FRN_ENTRY_LEN;
            let entry_frn = SearchIndexBytes::read_u64_at(self.bytes, entry_offset);
            if entry_frn != frn {
                break;
            }
            rows.push(SearchIndexBytes::read_u32_at(self.bytes, entry_offset + 8));
            idx += 1;
        }
        rows
    }

    /// Locate a terminal row matching `path` with exact display-component spelling.
    ///
    /// # Errors
    ///
    /// Returns an error if the segment or posting tables are malformed.
    pub fn find_exact_path_row(&self, path: &Pathlike) -> eyre::Result<Option<u32>> {
        let segments = path
            .as_str()
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        let Some(&last_display) = segments.last() else {
            return Ok(None);
        };
        let last_normalized = last_display.to_lowercase();
        let Some(segment_ids) = self.segment_ids_for_normalized(&last_normalized)? else {
            return Ok(None);
        };
        for segment_id in segment_ids {
            if self.segment(segment_id)?.display_bytes() != last_display.as_bytes() {
                continue;
            }
            for row_index in self.postings(segment_id)? {
                if self.row_terminal_segment_id(row_index)? != segment_id {
                    continue;
                }
                let terminal_node_index = self.row_terminal_node_index(row_index as usize)?;
                if self.node_depth(terminal_node_index) != segments.len() {
                    continue;
                }
                let mut node_index = terminal_node_index;
                let mut matched = true;
                for expected in segments.iter().rev() {
                    if self.node_segment(node_index).display_bytes() != expected.as_bytes() {
                        matched = false;
                        break;
                    }
                    if let Some(parent) = self.node_parent(node_index) {
                        node_index = parent;
                    }
                }
                if matched {
                    return Ok(Some(row_index));
                }
            }
        }
        Ok(None)
    }

    /// Compute the newest `modified_unix_ms` among live rows under `prefix_components`,
    /// excluding any row having a path segment below the prefix matching `excluded_segments`.
    /// Both `prefix_components` and `excluded_segments` must be lowercase normalized.
    ///
    /// # Errors
    ///
    /// Returns an error if index posting tables are malformed or cancellation is requested.
    pub fn subtree_max_modified_unix_ms(
        &self,
        prefix_components: &[String],
        excluded_segments: &[String],
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<Option<i64>> {
        Self::merged_subtree_max_modified_unix_ms(
            self,
            None,
            prefix_components,
            excluded_segments,
            cancel,
        )
    }

    /// Compute the newest `modified_unix_ms` under `prefix_components` across a base index
    /// and an optional live overlay, excluding rows with any relative segment in
    /// `excluded_segments`.
    ///
    /// # Errors
    ///
    /// Returns an error if index tables are malformed or cancellation is requested.
    pub fn merged_subtree_max_modified_unix_ms(
        base: &Self,
        overlay: Option<&Self>,
        prefix_components: &[String],
        excluded_segments: &[String],
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<Option<i64>> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        if prefix_components.is_empty() {
            return Ok(None);
        }
        let overlay = overlay.filter(|overlay| overlay.row_count() != 0);
        let mut max_modified: Option<i64> = None;
        let mut overridden_paths = FxHashSet::<Pathlike>::default();

        if let Some(overlay) = overlay {
            let candidates = overlay.prefix_candidate_rows(prefix_components)?;
            for (visited, row_index) in candidates.into_iter().enumerate() {
                if visited.is_multiple_of(4096)
                    && let Some(cancel) = cancel
                {
                    cancel.bail_if_cancelled()?;
                }
                let offset =
                    overlay.layout.terminal_offset + row_index as usize * SEARCH_INDEX_TERMINAL_LEN;
                let terminal_node_index = SearchIndexBytes::read_u32_at(overlay.bytes, offset);
                if !overlay.node_matches_subtree_without_excluded(
                    terminal_node_index,
                    prefix_components,
                    excluded_segments,
                ) {
                    continue;
                }
                let view = overlay.row_view(row_index as usize)?;
                overridden_paths.insert(view.path());
                if !view.has_deleted_entries
                    && let Some(modified) = view.modified_unix_ms
                {
                    max_modified = Some(max_modified.map_or(modified, |cur| cur.max(modified)));
                }
            }
        }

        let base_candidates = base.prefix_candidate_rows(prefix_components)?;
        for (visited, row_index) in base_candidates.into_iter().enumerate() {
            if visited.is_multiple_of(4096)
                && let Some(cancel) = cancel
            {
                cancel.bail_if_cancelled()?;
            }
            let offset =
                base.layout.terminal_offset + row_index as usize * SEARCH_INDEX_TERMINAL_LEN;
            let flags = base.bytes[offset + 4];
            if flags & TERMINAL_FLAG_DELETED != 0 || flags & TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS == 0
            {
                continue;
            }
            let modified = SearchIndexBytes::read_i64_at(base.bytes, offset + 13);
            if max_modified.is_some_and(|current| modified <= current) {
                continue;
            }
            let terminal_node_index = SearchIndexBytes::read_u32_at(base.bytes, offset);
            if !base.node_matches_subtree_without_excluded(
                terminal_node_index,
                prefix_components,
                excluded_segments,
            ) {
                continue;
            }
            if !overridden_paths.is_empty() {
                let path = base.row_view(row_index as usize)?.path();
                if overridden_paths.contains(&path) {
                    continue;
                }
            }
            max_modified = Some(modified);
        }

        Ok(max_modified)
    }

    fn prefix_candidate_rows(&self, prefix_components: &[String]) -> eyre::Result<Vec<u32>> {
        if prefix_components.len() == 1 {
            if self
                .segment_ids_for_normalized(&prefix_components[0])?
                .is_none()
            {
                return Ok(Vec::new());
            }
            let row_count = u32::try_from(self.row_count())
                .map_err(|error| eyre::eyre!("Search index row count exceeds u32: {error}"))?;
            return Ok((0..row_count).collect());
        }

        let mut distinct = prefix_components.to_vec();
        distinct.sort_unstable();
        distinct.dedup();

        let mut component_segments = Vec::with_capacity(distinct.len());
        for component in &distinct {
            let Some(segment_ids) = self.segment_ids_for_normalized(component)? else {
                return Ok(Vec::new());
            };
            let segment_ids = segment_ids.collect::<Vec<_>>();
            let mut total_postings = 0_usize;
            for &segment_id in &segment_ids {
                let range_offset = self.layout.posting_range_offset
                    + segment_id as usize * SEARCH_INDEX_POSTING_RANGE_LEN;
                total_postings +=
                    SearchIndexBytes::read_u32_at(self.bytes, range_offset + 4) as usize;
            }
            if total_postings == 0 {
                return Ok(Vec::new());
            }
            component_segments.push((total_postings, segment_ids));
        }
        component_segments.sort_unstable_by_key(|&(total_postings, _)| total_postings);

        let mut iter = component_segments.into_iter();
        let Some((_, rarest_segments)) = iter.next() else {
            return Ok(Vec::new());
        };
        let mut candidates = Vec::new();
        for segment_id in rarest_segments {
            candidates.extend(self.postings(segment_id)?);
        }
        candidates.sort_unstable();
        candidates.dedup();

        for (_, segment_ids) in iter {
            if candidates.is_empty() {
                break;
            }
            let mut next_rows = Vec::new();
            for segment_id in segment_ids {
                next_rows.extend(self.postings(segment_id)?);
            }
            next_rows.sort_unstable();
            next_rows.dedup();
            // Intersect sorted `candidates` with sorted `next_rows` in place.
            let mut left = 0_usize;
            let mut right = 0_usize;
            let mut write = 0_usize;
            while left < candidates.len() && right < next_rows.len() {
                match candidates[left].cmp(&next_rows[right]) {
                    std::cmp::Ordering::Less => left += 1,
                    std::cmp::Ordering::Greater => right += 1,
                    std::cmp::Ordering::Equal => {
                        candidates[write] = candidates[left];
                        write += 1;
                        left += 1;
                        right += 1;
                    }
                }
            }
            candidates.truncate(write);
        }

        Ok(candidates)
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
        let terminal_offset = self.terminal_row_offset(row_index)?;
        let terminal_node_index = SearchIndexBytes::read_u32_at(self.bytes, terminal_offset);
        let flags = self.bytes[terminal_offset + 4];
        let has_deleted_entries = flags & TERMINAL_FLAG_DELETED != 0;
        let frn = (flags & TERMINAL_FLAG_HAS_FRN != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.bytes, terminal_offset + 5));
        let modified_unix_ms = (flags & TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS != 0)
            .then(|| SearchIndexBytes::read_i64_at(self.bytes, terminal_offset + 13));
        let size_bytes = (flags & TERMINAL_FLAG_HAS_SIZE_BYTES != 0)
            .then(|| SearchIndexBytes::read_u64_at(self.bytes, terminal_offset + 21));

        Ok(SearchIndexPathRowView {
            parsed: self.clone(),
            terminal_node_index,
            has_deleted_entries,
            frn,
            modified_unix_ms,
            size_bytes,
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

    fn terminal_row_offset(&self, row_index: usize) -> eyre::Result<usize> {
        if row_index >= self.layout.terminal_count {
            bail!(
                "Corrupt search index: requested terminal row {} but index contains {} rows",
                row_index,
                self.layout.terminal_count
            );
        }

        Ok(self.layout.terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN)
    }

    fn row_terminal_node_index(&self, row_index: usize) -> eyre::Result<u32> {
        let terminal_offset = self.terminal_row_offset(row_index)?;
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

    fn node_matches_subtree_without_excluded(
        &self,
        terminal_node_index: u32,
        prefix_components: &[String],
        excluded_segments: &[String],
    ) -> bool {
        let row_depth = self.node_depth(terminal_node_index);
        let prefix_depth = prefix_components.len();
        if row_depth < prefix_depth {
            return false;
        }

        let mut node_index = terminal_node_index;
        for _ in 0..row_depth - prefix_depth {
            if !excluded_segments.is_empty() {
                let normalized = self.node_segment(node_index).normalized;
                if excluded_segments
                    .iter()
                    .any(|excluded| excluded.as_str() == normalized)
                {
                    return false;
                }
            }
            let Some(parent) = self.node_parent(node_index) else {
                return false;
            };
            node_index = parent;
        }

        for expected_component in prefix_components.iter().rev() {
            if self.node_segment(node_index).normalized != expected_component.as_str() {
                return false;
            }
            if let Some(parent) = self.node_parent(node_index) {
                node_index = parent;
            }
        }

        true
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
