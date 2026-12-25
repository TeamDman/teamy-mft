use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_NODE_LEN;
use super::SEARCH_INDEX_POSTING_RANGE_LEN;
use super::SEARCH_INDEX_POSTING_ROW_LEN;
use super::SEARCH_INDEX_TERMINAL_LEN;
use super::SearchIndexBodyPrefix;
use super::SearchIndexBytes;
use super::SearchIndexLayoutCounts;
use eyre::ContextCompat;
use eyre::bail;
use tracing::info_span;

/// Byte offsets of the fixed query tables following the variable-length text tables.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexLayout {
    pub(super) path_node: usize,
    pub(super) terminal: usize,
    pub(super) posting_range: usize,
    pub(super) posting_row_id: usize,
    pub(super) normalized_segment_range: usize,
    pub(super) normalized_segment_id: usize,
    pub(super) extension_posting_range: usize,
    pub(super) extension_posting_row_id: usize,
    pub(super) trigram_posting_range: usize,
    pub(super) trigram_posting_segment_id: usize,
    pub(super) bracketed_token_posting_range: usize,
    pub(super) bracketed_token_posting_row_id: usize,
    pub(super) end: usize,
}

impl SearchIndexLayout {
    pub(super) fn from_counts(
        cursor: usize,
        counts: SearchIndexLayoutCounts,
    ) -> eyre::Result<Self> {
        let path_node_bytes_len = counts
            .path_nodes
            .checked_mul(SEARCH_INDEX_NODE_LEN)
            .wrap_err("Search index path-node table length overflow")?;
        let terminal_bytes_len = counts
            .terminals
            .checked_mul(SEARCH_INDEX_TERMINAL_LEN)
            .wrap_err("Search index terminal table length overflow")?;
        let posting_range_bytes_len = counts
            .segments
            .checked_mul(SEARCH_INDEX_POSTING_RANGE_LEN)
            .wrap_err("Search index posting-range table length overflow")?;
        let posting_row_id_bytes_len = counts
            .posting_row_ids
            .checked_mul(SEARCH_INDEX_POSTING_ROW_LEN)
            .wrap_err("Search index posting row-id table length overflow")?;
        let normalized_segment_range_bytes_len = counts
            .normalized_segments
            .checked_mul(SEARCH_INDEX_POSTING_RANGE_LEN)
            .wrap_err("Search index normalized-segment range table length overflow")?;
        let normalized_segment_id_bytes_len = counts
            .normalized_segment_ids
            .checked_mul(SEARCH_INDEX_POSTING_ROW_LEN)
            .wrap_err("Search index normalized-segment id table length overflow")?;
        let extension_posting_range_bytes_len = counts
            .extensions
            .checked_mul(SEARCH_INDEX_POSTING_RANGE_LEN)
            .wrap_err("Search index extension posting-range table length overflow")?;
        let extension_posting_row_id_bytes_len = counts
            .extension_posting_row_ids
            .checked_mul(SEARCH_INDEX_POSTING_ROW_LEN)
            .wrap_err("Search index extension posting row-id table length overflow")?;
        let trigram_posting_range_bytes_len = counts
            .trigrams
            .checked_mul(SEARCH_INDEX_POSTING_RANGE_LEN)
            .wrap_err("Search index trigram posting-range table length overflow")?;
        let trigram_posting_segment_id_bytes_len = counts
            .trigram_posting_segment_ids
            .checked_mul(SEARCH_INDEX_POSTING_ROW_LEN)
            .wrap_err("Search index trigram posting segment-id table length overflow")?;
        let bracketed_token_posting_range_bytes_len = counts
            .bracketed_tokens
            .checked_mul(SEARCH_INDEX_POSTING_RANGE_LEN)
            .wrap_err("Search index bracketed-token posting-range table length overflow")?;
        let bracketed_token_posting_row_id_bytes_len = counts
            .bracketed_token_posting_row_ids
            .checked_mul(SEARCH_INDEX_POSTING_ROW_LEN)
            .wrap_err("Search index bracketed-token posting row-id table length overflow")?;

        let path_node = cursor;
        let terminal = path_node
            .checked_add(path_node_bytes_len)
            .wrap_err("Search index terminal offset overflow")?;
        let posting_range = terminal
            .checked_add(terminal_bytes_len)
            .wrap_err("Search index posting-range offset overflow")?;
        let posting_row_id = posting_range
            .checked_add(posting_range_bytes_len)
            .wrap_err("Search index posting row-id offset overflow")?;
        let normalized_segment_range = posting_row_id
            .checked_add(posting_row_id_bytes_len)
            .wrap_err("Search index normalized-segment range offset overflow")?;
        let normalized_segment_id = normalized_segment_range
            .checked_add(normalized_segment_range_bytes_len)
            .wrap_err("Search index normalized-segment id offset overflow")?;
        let extension_posting_range = normalized_segment_id
            .checked_add(normalized_segment_id_bytes_len)
            .wrap_err("Search index extension posting-range offset overflow")?;
        let extension_posting_row_id = extension_posting_range
            .checked_add(extension_posting_range_bytes_len)
            .wrap_err("Search index extension posting row-id offset overflow")?;
        let trigram_posting_range = extension_posting_row_id
            .checked_add(extension_posting_row_id_bytes_len)
            .wrap_err("Search index trigram posting-range offset overflow")?;
        let trigram_posting_segment_id = trigram_posting_range
            .checked_add(trigram_posting_range_bytes_len)
            .wrap_err("Search index trigram posting segment-id offset overflow")?;
        let bracketed_token_posting_range = trigram_posting_segment_id
            .checked_add(trigram_posting_segment_id_bytes_len)
            .wrap_err("Search index bracketed-token posting-range offset overflow")?;
        let bracketed_token_posting_row_id = bracketed_token_posting_range
            .checked_add(bracketed_token_posting_range_bytes_len)
            .wrap_err("Search index bracketed-token posting row-id offset overflow")?;
        let end = bracketed_token_posting_row_id
            .checked_add(bracketed_token_posting_row_id_bytes_len)
            .wrap_err("Search index end offset overflow")?;

        Ok(Self {
            path_node,
            terminal,
            posting_range,
            posting_row_id,
            normalized_segment_range,
            normalized_segment_id,
            extension_posting_range,
            extension_posting_row_id,
            trigram_posting_range,
            trigram_posting_segment_id,
            bracketed_token_posting_range,
            bracketed_token_posting_row_id,
            end,
        })
    }

    pub(super) fn validate(
        &self,
        bytes: &[u8],
        body_prefix: &SearchIndexBodyPrefix,
        terminal_count: usize,
        segment_count: usize,
    ) -> eyre::Result<()> {
        info_span!("validate_search_index_path_nodes").in_scope(|| {
            Self::validate_path_nodes(
                bytes,
                self.path_node,
                body_prefix.path_node_count,
                segment_count,
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_terminals").in_scope(|| {
            Self::validate_terminal_rows(
                bytes,
                self.terminal,
                terminal_count,
                body_prefix.path_node_count,
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_postings").in_scope(|| {
            Self::validate_posting_table(
                bytes,
                self.posting_range,
                self.posting_row_id,
                body_prefix.segment_count,
                body_prefix.posting_row_id_count,
                terminal_count,
                "segment",
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_normalized_segments").in_scope(|| {
            Self::validate_posting_table(
                bytes,
                self.normalized_segment_range,
                self.normalized_segment_id,
                body_prefix.normalized_segment_count,
                body_prefix.normalized_segment_id_count,
                segment_count,
                "normalized segment",
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_extension_postings").in_scope(|| {
            Self::validate_posting_table(
                bytes,
                self.extension_posting_range,
                self.extension_posting_row_id,
                body_prefix.extension_count,
                body_prefix.extension_posting_row_id_count,
                terminal_count,
                "extension suffix",
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_trigram_postings").in_scope(|| {
            Self::validate_posting_table(
                bytes,
                self.trigram_posting_range,
                self.trigram_posting_segment_id,
                body_prefix.trigram_count,
                body_prefix.trigram_posting_segment_id_count,
                segment_count,
                "trigram",
            )?;
            Ok::<(), eyre::Report>(())
        })?;
        info_span!("validate_search_index_bracketed_token_postings").in_scope(|| {
            Self::validate_posting_table(
                bytes,
                self.bracketed_token_posting_range,
                self.bracketed_token_posting_row_id,
                body_prefix.bracketed_token_count,
                body_prefix.bracketed_token_posting_row_id_count,
                terminal_count,
                "bracketed token",
            )?;
            Ok::<(), eyre::Report>(())
        })?;

        Ok(())
    }

    fn validate_path_nodes(
        bytes: &[u8],
        path_node_offset: usize,
        path_node_count: usize,
        segment_count: usize,
    ) -> eyre::Result<()> {
        for node_index in 0..path_node_count {
            let node_offset = path_node_offset + node_index * SEARCH_INDEX_NODE_LEN;
            let segment_id = SearchIndexBytes::read_u32_at(bytes, node_offset) as usize;
            let parent_node_index = SearchIndexBytes::read_u32_at(bytes, node_offset + 4);

            if segment_id >= segment_count {
                bail!(
                    "Corrupt search index: path node {} references missing segment {}",
                    node_index,
                    segment_id
                );
            }
            if parent_node_index != NO_PARENT_NODE && parent_node_index as usize >= path_node_count
            {
                bail!(
                    "Corrupt search index: path node {} references missing parent {}",
                    node_index,
                    parent_node_index
                );
            }
        }

        Ok(())
    }

    fn validate_terminal_rows(
        bytes: &[u8],
        terminal_offset: usize,
        terminal_count: usize,
        path_node_count: usize,
    ) -> eyre::Result<()> {
        for row_index in 0..terminal_count {
            let terminal_row_offset = terminal_offset + row_index * SEARCH_INDEX_TERMINAL_LEN;
            let terminal_node_index =
                SearchIndexBytes::read_u32_at(bytes, terminal_row_offset) as usize;
            if terminal_node_index >= path_node_count {
                bail!(
                    "Corrupt search index: terminal row {} references missing path node {}",
                    row_index,
                    terminal_node_index
                );
            }
        }

        Ok(())
    }

    fn validate_posting_table(
        bytes: &[u8],
        posting_range_offset: usize,
        posting_row_id_offset: usize,
        entry_count: usize,
        posting_row_id_count: usize,
        max_posting_id_exclusive: usize,
        entry_kind: &str,
    ) -> eyre::Result<()> {
        for entry_index in 0..entry_count {
            let range_offset = posting_range_offset + entry_index * SEARCH_INDEX_POSTING_RANGE_LEN;
            let posting_start = SearchIndexBytes::read_u32_at(bytes, range_offset) as usize;
            let posting_len = SearchIndexBytes::read_u32_at(bytes, range_offset + 4) as usize;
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

            let mut previous: Option<usize> = None;
            for posting_index in posting_start..posting_end {
                let row_id_offset =
                    posting_row_id_offset + posting_index * SEARCH_INDEX_POSTING_ROW_LEN;
                let row_id = SearchIndexBytes::read_u32_at(bytes, row_id_offset) as usize;
                if row_id >= max_posting_id_exclusive {
                    bail!(
                        "Corrupt search index: {} {} posting references missing target id {}",
                        entry_kind,
                        entry_index,
                        row_id
                    );
                }
                if let Some(prev) = previous
                    && row_id <= prev
                {
                    bail!(
                        "Corrupt search index: {} {} postings are not strictly ascending ({} followed by {})",
                        entry_kind,
                        entry_index,
                        prev,
                        row_id
                    );
                }
                previous = Some(row_id);
            }
        }

        Ok(())
    }
}
