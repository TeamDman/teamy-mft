use crate::search_index::SearchIndexHeader;

pub const SEARCH_INDEX_MAGIC: &[u8; 8] = SearchIndexHeader::MAGIC;
pub const SEARCH_INDEX_VERSION: u16 = SearchIndexHeader::CURRENT_VERSION;
pub const SEARCH_INDEX_HEADER_LEN: usize = SearchIndexHeader::ENCODED_LEN;
