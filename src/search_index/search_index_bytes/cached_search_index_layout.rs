use super::ExtensionByteSpan;
use super::SEARCH_INDEX_TRIGRAM_LEN;
use super::SegmentByteSpan;
use std::sync::Arc;

/// Lifetime-free cached table offsets and span metadata parsed once from a `SearchIndexBytes`.
///
/// Retaining this layout beside a `MappedSearchIndex` or overlay byte buffer lets repeated queries
/// construct a [`super::ParsedSearchIndex`] in O(1) without rescanning millions of segments.
#[derive(Debug, Clone)]
pub struct CachedSearchIndexLayout {
    pub(super) expected_bytes_len: usize,
    pub(super) trie_start: usize,
    pub(super) trie_len: usize,
    pub(super) bracketed_token_trie_start: usize,
    pub(super) bracketed_token_trie_len: usize,
    pub(super) segment_spans: Arc<[SegmentByteSpan]>,
    pub(super) extension_spans: Arc<[ExtensionByteSpan]>,
    pub(super) trigrams: Arc<[[u8; SEARCH_INDEX_TRIGRAM_LEN]]>,
    pub(super) normalized_segment_count: usize,
    pub(super) bracketed_token_count: usize,
    pub(super) path_node_offset: usize,
    pub(super) terminal_offset: usize,
    pub(super) terminal_count: usize,
    pub(super) posting_range_offset: usize,
    pub(super) posting_row_id_offset: usize,
    pub(super) posting_row_id_count: usize,
    pub(super) normalized_segment_range_offset: usize,
    pub(super) normalized_segment_id_offset: usize,
    pub(super) normalized_segment_id_count: usize,
    pub(super) extension_posting_range_offset: usize,
    pub(super) extension_posting_row_id_offset: usize,
    pub(super) extension_posting_row_id_count: usize,
    pub(super) trigram_posting_range_offset: usize,
    pub(super) trigram_posting_segment_id_offset: usize,
    pub(super) trigram_posting_segment_id_count: usize,
    pub(super) bracketed_token_posting_range_offset: usize,
    pub(super) bracketed_token_posting_row_id_offset: usize,
    pub(super) bracketed_token_posting_row_id_count: usize,
    pub(super) frn_index_offset: usize,
    pub(super) frn_entry_count: usize,
}
