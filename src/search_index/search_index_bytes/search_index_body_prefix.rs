use super::SearchIndexBytes;
use eyre::bail;

/// Decoded table counts and trie byte ranges preceding the query tables.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexBodyPrefix {
    pub(super) cursor: usize,
    pub(super) segment_count: usize,
    pub(super) normalized_segment_count: usize,
    pub(super) extension_count: usize,
    pub(super) trigram_count: usize,
    pub(super) bracketed_token_count: usize,
    pub(super) path_node_count: usize,
    pub(super) posting_row_id_count: usize,
    pub(super) normalized_segment_id_count: usize,
    pub(super) extension_posting_row_id_count: usize,
    pub(super) trigram_posting_segment_id_count: usize,
    pub(super) bracketed_token_posting_row_id_count: usize,
    pub(super) frn_entry_count: usize,
    pub(super) trie_start: usize,
    pub(super) trie_len: usize,
    pub(super) bracketed_token_trie_start: usize,
    pub(super) bracketed_token_trie_len: usize,
}

impl SearchIndexBodyPrefix {
    pub(super) fn parse(bytes: &[u8], body_start: usize) -> eyre::Result<Self> {
        let mut cursor = body_start;
        let segment_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let normalized_segment_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let extension_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trigram_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let bracketed_token_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let path_node_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trie_len = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let bracketed_token_trie_len = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let posting_row_id_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let normalized_segment_id_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let extension_posting_row_id_count =
            SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trigram_posting_segment_id_count =
            SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let bracketed_token_posting_row_id_count =
            SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let frn_entry_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;

        let trie_start = cursor;
        let trie_end = trie_start
            .checked_add(trie_len)
            .ok_or_else(|| eyre::eyre!("Search index trie length overflow"))?;
        if trie_end > bytes.len() {
            bail!(
                "Corrupt search index: truncated segment trie payload (expected {} bytes, have {})",
                trie_len,
                bytes.len().saturating_sub(trie_start)
            );
        }

        let bracketed_token_trie_start = trie_end;
        let bracketed_token_trie_end = bracketed_token_trie_start
            .checked_add(bracketed_token_trie_len)
            .ok_or_else(|| eyre::eyre!("Search index bracketed-token trie length overflow"))?;
        if bracketed_token_trie_end > bytes.len() {
            bail!(
                "Corrupt search index: truncated bracketed-token trie payload (expected {} bytes, have {})",
                bracketed_token_trie_len,
                bytes.len().saturating_sub(bracketed_token_trie_start)
            );
        }

        cursor = bracketed_token_trie_end;

        Ok(Self {
            cursor,
            segment_count,
            normalized_segment_count,
            extension_count,
            trigram_count,
            bracketed_token_count,
            path_node_count,
            posting_row_id_count,
            normalized_segment_id_count,
            extension_posting_row_id_count,
            trigram_posting_segment_id_count,
            bracketed_token_posting_row_id_count,
            frn_entry_count,
            trie_start,
            trie_len,
            bracketed_token_trie_start,
            bracketed_token_trie_len,
        })
    }
}
