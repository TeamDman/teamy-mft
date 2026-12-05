use super::SearchIndexBytes;
use eyre::bail;

/// Decoded table counts and the borrowed segment trie preceding the query tables.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexBodyPrefix<'a> {
    pub(super) cursor: usize,
    pub(super) segment_count: usize,
    pub(super) extension_count: usize,
    pub(super) trigram_count: usize,
    pub(super) path_node_count: usize,
    pub(super) posting_row_id_count: usize,
    pub(super) extension_posting_row_id_count: usize,
    pub(super) trigram_posting_segment_id_count: usize,
    pub(super) trie_bytes: &'a [u8],
}

impl<'a> SearchIndexBodyPrefix<'a> {
    pub(super) fn parse(
        bytes: &'a [u8],
        body_start: usize,
    ) -> eyre::Result<SearchIndexBodyPrefix<'a>> {
        let mut cursor = body_start;
        let segment_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let extension_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trigram_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let path_node_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trie_len = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let posting_row_id_count = SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let extension_posting_row_id_count =
            SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;
        let trigram_posting_segment_id_count =
            SearchIndexBytes::read_u32(bytes, &mut cursor) as usize;

        let trie_end = cursor
            .checked_add(trie_len)
            .ok_or_else(|| eyre::eyre!("Search index trie length overflow"))?;
        if trie_end > bytes.len() {
            bail!(
                "Corrupt search index: truncated segment trie payload (expected {} bytes, have {})",
                trie_len,
                bytes.len().saturating_sub(cursor)
            );
        }

        let trie_bytes = &bytes[cursor..trie_end];
        cursor = trie_end;

        Ok(SearchIndexBodyPrefix {
            cursor,
            segment_count,
            extension_count,
            trigram_count,
            path_node_count,
            posting_row_id_count,
            extension_posting_row_id_count,
            trigram_posting_segment_id_count,
            trie_bytes,
        })
    }
}
