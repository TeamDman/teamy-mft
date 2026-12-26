/// Number of entries in each fixed table used to compute its byte layout.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexLayoutCounts {
    pub(super) segments: usize,
    pub(super) normalized_segments: usize,
    pub(super) extensions: usize,
    pub(super) trigrams: usize,
    pub(super) bracketed_tokens: usize,
    pub(super) path_nodes: usize,
    pub(super) terminals: usize,
    pub(super) posting_row_ids: usize,
    pub(super) normalized_segment_ids: usize,
    pub(super) extension_posting_row_ids: usize,
    pub(super) trigram_posting_segment_ids: usize,
    pub(super) bracketed_token_posting_row_ids: usize,
    pub(super) frn_entries: usize,
}
