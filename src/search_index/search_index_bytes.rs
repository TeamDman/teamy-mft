use crate::search_index::IndexState;
use crate::search_index::IndexStateIdentity;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::SearchIndexHeader;
use crate::search_index::format::SEARCH_INDEX_HEADER_LEN;
use eyre::Context;
use eyre::bail;
use std::sync::Arc;
use teamy_cancellation::CancellationScope;
use tracing::info_span;
use zerotrie::ZeroTriePerfectHash;

mod parse_mode;
mod parsed_search_index;
mod search_index_body_prefix;
mod search_index_bytes_mut;
mod search_index_extension_suffix_view;
mod search_index_layout;
mod search_index_layout_counts;
mod search_index_node_record;
mod search_index_path_row_view;
mod search_index_path_segment_iter;
mod search_index_path_segment_view;
mod search_index_posting_iter;
mod search_index_row_iter;
mod search_index_serialization_tables;

use parse_mode::ParseMode;
pub use parsed_search_index::ParsedSearchIndex;
use search_index_body_prefix::SearchIndexBodyPrefix;
pub use search_index_bytes_mut::SearchIndexBytesMut;
pub use search_index_extension_suffix_view::SearchIndexExtensionSuffixView;
use search_index_layout::SearchIndexLayout;
use search_index_layout_counts::SearchIndexLayoutCounts;
use search_index_node_record::SearchIndexNodeRecord;
pub use search_index_path_row_view::SearchIndexPathRowView;
pub use search_index_path_segment_iter::SearchIndexPathSegmentIter;
pub use search_index_path_segment_view::SearchIndexPathSegmentView;
pub use search_index_posting_iter::SearchIndexPostingIter;
pub use search_index_row_iter::SearchIndexRowIter;
use search_index_serialization_tables::SearchIndexSerializationTables;

const SEARCH_INDEX_BODY_PREFIX_LEN: usize = 4 + 4 + 4 + 4 + 4 + 4 + 4 + 4;
const SEARCH_INDEX_SEGMENT_LEN_PREFIX: usize = 4 + 4;
const SEARCH_INDEX_EXTENSION_SUFFIX_LEN_PREFIX: usize = 4;
const SEARCH_INDEX_TRIGRAM_LEN: usize = 3;
const SEARCH_INDEX_NODE_LEN: usize = 4 + 4;
const SEARCH_INDEX_TERMINAL_LEN: usize = 4 + 1;
const SEARCH_INDEX_POSTING_RANGE_LEN: usize = 4 + 4;
const SEARCH_INDEX_POSTING_ROW_LEN: usize = 4;
const NO_PARENT_NODE: u32 = u32::MAX;

/// Borrowed encoded index bytes; parsing checks the header and table layout.
#[derive(Debug, Clone, Copy)]
pub struct SearchIndexBytes<'a> {
    bytes: &'a [u8],
}

impl<'a> SearchIndexBytes<'a> {
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    #[must_use]
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// # Errors
    ///
    /// Returns an error if the index body is truncated, malformed, or contains
    /// invalid UTF-8 payloads.
    pub fn parse(&self) -> eyre::Result<ParsedSearchIndex<'a>> {
        self.parse_body(ParseMode::Validated)
    }

    /// # Errors
    ///
    /// Returns an error if the index header/body prefix or segment payloads are
    /// truncated or malformed. This skips the expensive full-table structural
    /// validation passes and is intended for trusted query-time reads of
    /// search indexes written by this binary.
    pub fn parse_trusted_for_query(&self) -> eyre::Result<ParsedSearchIndex<'a>> {
        self.parse_body(ParseMode::Trusted)
    }

    /// # Errors
    ///
    /// Returns an error if the bytes are too short to contain a full header or
    /// if the header magic, flags or drive letter is invalid.
    pub fn header(&self) -> eyre::Result<SearchIndexHeader> {
        let header = SearchIndexHeader::decode(self.bytes)?;
        let state_end = SEARCH_INDEX_HEADER_LEN
            .checked_add(usize::try_from(header.state_len)?)
            .ok_or_else(|| eyre::eyre!("Search index state length overflow"))?;
        eyre::ensure!(
            state_end <= self.bytes.len(),
            "Truncated search index state payload"
        );
        Ok(header)
    }

    /// Read the format version before decoding version-specific header fields.
    ///
    /// # Errors
    ///
    /// Returns an error for a truncated prefix or invalid file magic.
    pub fn version(&self) -> eyre::Result<u16> {
        SearchIndexHeader::read_version(self.bytes)
    }

    /// Decode the replayable identities and journal cursor published with this index.
    ///
    /// # Errors
    ///
    /// Returns an error if the header or persisted state is malformed.
    pub fn state(&self) -> eyre::Result<Option<IndexState>> {
        self.state_inner(None)
    }

    /// Decode persisted identities and their cursor while observing startup cancellation.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed state or when cancellation interrupts decoding
    /// or rebuilding the identity graph's parent lookup cache.
    pub fn state_with_cancel(
        &self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Option<IndexState>> {
        self.state_inner(Some(cancel))
    }

    fn state_inner(&self, cancel: Option<&CancellationScope>) -> eyre::Result<Option<IndexState>> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        let header = self.header()?;
        if header.state_len == 0 {
            return Ok(None);
        }
        let end = SEARCH_INDEX_HEADER_LEN + usize::try_from(header.state_len)?;
        let state_bytes = &self.bytes[SEARCH_INDEX_HEADER_LEN..end];
        let state = match cancel {
            Some(cancel) => IndexState::decode_with_cancel(state_bytes, cancel)?,
            None => IndexState::decode(state_bytes)?,
        };
        if let IndexState::Base(snapshot) = &state {
            eyre::ensure!(
                snapshot.graph.drive_letter == header.drive_letter,
                "Persisted graph drive does not match search index header"
            );
        }
        Ok(Some(state))
    }

    /// Read the generation prefix without decoding the persisted identity graph.
    ///
    /// # Errors
    ///
    /// Returns an error if the header or state identity prefix is malformed.
    pub fn state_identity(&self) -> eyre::Result<Option<IndexStateIdentity>> {
        let header = self.header()?;
        if header.state_len == 0 {
            return Ok(None);
        }
        let end = SEARCH_INDEX_HEADER_LEN + usize::try_from(header.state_len)?;
        IndexStateIdentity::decode(&self.bytes[SEARCH_INDEX_HEADER_LEN..end]).map(Some)
    }

    /// Read the saved journal position without decoding the identity graph.
    ///
    /// # Errors
    ///
    /// Returns an error if the header or persisted journal prefix is malformed.
    pub fn journal_cursor(&self) -> eyre::Result<Option<IndexedJournalCursor>> {
        let header = self.header()?;
        if header.state_len == 0 {
            return Ok(None);
        }
        let end = SEARCH_INDEX_HEADER_LEN + usize::try_from(header.state_len)?;
        IndexedJournalCursor::decode_state_prefix(&self.bytes[SEARCH_INDEX_HEADER_LEN..end])
    }

    /// # Errors
    ///
    /// Returns an error if the index body is truncated, malformed, or contains
    /// invalid UTF-8 payloads.
    pub fn row_views(&self) -> eyre::Result<SearchIndexRowIter<'a>> {
        Ok(self.parse_body(ParseMode::Validated)?.row_views())
    }

    /// # Errors
    ///
    /// Returns an error if the index body cannot be parsed or `row_index` is
    /// out of bounds.
    pub fn row_view(&self, row_index: usize) -> eyre::Result<SearchIndexPathRowView<'a>> {
        self.parse_body(ParseMode::Validated)?.row_view(row_index)
    }

    /// # Errors
    ///
    /// Returns an error if the index body cannot be parsed.
    pub fn trie(&self) -> eyre::Result<&'a ZeroTriePerfectHash<[u8]>> {
        Ok(self.parse_body(ParseMode::Validated)?.trie())
    }

    fn parse_body(&self, mode: ParseMode) -> eyre::Result<ParsedSearchIndex<'a>> {
        let header = {
            let _span = info_span!("parse_search_index_header").entered();
            self.header()?
        };
        let body_start = SEARCH_INDEX_HEADER_LEN + usize::try_from(header.state_len)?;
        if self.bytes.len().saturating_sub(body_start) < SEARCH_INDEX_BODY_PREFIX_LEN {
            bail!(
                "Invalid search index body: expected at least {} bytes after header, got {}",
                SEARCH_INDEX_BODY_PREFIX_LEN,
                self.bytes.len().saturating_sub(body_start)
            );
        }

        let terminal_count = usize::try_from(header.node_count).wrap_err_with(|| {
            format!(
                "Search index terminal count {} does not fit into usize",
                header.node_count
            )
        })?;

        let body_prefix = {
            let _span = info_span!("parse_search_index_body_prefix").entered();
            SearchIndexBodyPrefix::parse(self.bytes, body_start)?
        };
        let mut cursor = body_prefix.cursor;
        let segments = {
            let _span = info_span!("parse_search_index_segments").entered();
            self.parse_segments(&mut cursor, body_prefix.segment_count, mode)?
        };
        let extension_suffixes = {
            let _span = info_span!("parse_search_index_extensions").entered();
            self.parse_extension_suffixes(&mut cursor, body_prefix.extension_count, mode)?
        };
        let trigrams = {
            let _span = info_span!("parse_search_index_trigrams").entered();
            self.parse_trigrams(&mut cursor, body_prefix.trigram_count)?
        };

        let layout = {
            let _span = info_span!("compute_search_index_layout").entered();
            SearchIndexLayout::from_counts(
                cursor,
                SearchIndexLayoutCounts {
                    segments: body_prefix.segment_count,
                    extensions: body_prefix.extension_count,
                    trigrams: body_prefix.trigram_count,
                    path_nodes: body_prefix.path_node_count,
                    terminals: terminal_count,
                    posting_row_ids: body_prefix.posting_row_id_count,
                    extension_posting_row_ids: body_prefix.extension_posting_row_id_count,
                    trigram_posting_segment_ids: body_prefix.trigram_posting_segment_id_count,
                },
            )?
        };
        let path_node_offset = layout.path_node;
        let terminal_offset = layout.terminal;
        let posting_range_offset = layout.posting_range;
        let posting_row_id_offset = layout.posting_row_id;
        let extension_posting_range_offset = layout.extension_posting_range;
        let extension_posting_row_id_offset = layout.extension_posting_row_id;
        let trigram_posting_range_offset = layout.trigram_posting_range;
        let trigram_posting_segment_id_offset = layout.trigram_posting_segment_id;
        let end = layout.end;
        if end != self.bytes.len() {
            bail!(
                "Corrupt search index: expected {} bytes total from encoded section counts, found {}",
                end,
                self.bytes.len()
            );
        }

        if mode.should_validate() {
            layout.validate(self.bytes, &body_prefix, terminal_count, &segments)?;
        }

        Ok(ParsedSearchIndex {
            bytes: self.bytes,
            trie_bytes: body_prefix.trie_bytes,
            segments,
            extension_suffixes,
            trigrams,
            path_node_offset,
            terminal_offset,
            terminal_count,
            posting_range_offset,
            posting_row_id_offset,
            posting_row_id_count: body_prefix.posting_row_id_count,
            extension_posting_range_offset,
            extension_posting_row_id_offset,
            extension_posting_row_id_count: body_prefix.extension_posting_row_id_count,
            trigram_posting_range_offset,
            trigram_posting_segment_id_offset,
            trigram_posting_segment_id_count: body_prefix.trigram_posting_segment_id_count,
        })
    }

    fn parse_segments(
        &self,
        cursor: &mut usize,
        segment_count: usize,
        mode: ParseMode,
    ) -> eyre::Result<Arc<[SearchIndexPathSegmentView<'a>]>> {
        let mut segments = Vec::with_capacity(segment_count);
        for segment_index in 0..segment_count {
            if self.bytes.len() < *cursor + SEARCH_INDEX_SEGMENT_LEN_PREFIX {
                bail!(
                    "Corrupt search index: truncated segment header at segment {}",
                    segment_index
                );
            }

            let display_len = Self::read_u32(self.bytes, cursor) as usize;
            let normalized_len = Self::read_u32(self.bytes, cursor) as usize;
            let display_end = *cursor + display_len;
            let normalized_end = display_end + normalized_len;
            if normalized_end > self.bytes.len() {
                bail!(
                    "Corrupt search index: truncated segment payload at segment {}",
                    segment_index
                );
            }

            let display_bytes = &self.bytes[*cursor..display_end];
            if mode.should_validate() {
                std::str::from_utf8(display_bytes).wrap_err_with(|| {
                    format!("Invalid UTF-8 display segment payload at segment {segment_index}")
                })?;
            }
            let normalized_bytes = &self.bytes[display_end..normalized_end];
            let normalized = if mode.should_validate() {
                std::str::from_utf8(normalized_bytes).wrap_err_with(|| {
                    format!("Invalid UTF-8 normalized segment payload at segment {segment_index}")
                })?
            } else {
                // SAFETY: trusted query parsing is only used for search indexes
                // written by this binary, which serializes normalized path
                // segments from valid Rust `str` values.
                unsafe { std::str::from_utf8_unchecked(normalized_bytes) }
            };
            segments.push(SearchIndexPathSegmentView {
                display_bytes,
                normalized,
            });
            *cursor = normalized_end;
        }

        Ok(Arc::<[SearchIndexPathSegmentView<'a>]>::from(segments))
    }

    fn parse_extension_suffixes(
        &self,
        cursor: &mut usize,
        extension_count: usize,
        mode: ParseMode,
    ) -> eyre::Result<Arc<[SearchIndexExtensionSuffixView<'a>]>> {
        let mut extension_suffixes = Vec::with_capacity(extension_count);
        for extension_index in 0..extension_count {
            if self.bytes.len() < *cursor + SEARCH_INDEX_EXTENSION_SUFFIX_LEN_PREFIX {
                bail!(
                    "Corrupt search index: truncated extension suffix header at index {}",
                    extension_index
                );
            }

            let normalized_len = Self::read_u32(self.bytes, cursor) as usize;
            let normalized_end = *cursor + normalized_len;
            if normalized_end > self.bytes.len() {
                bail!(
                    "Corrupt search index: truncated extension suffix payload at index {}",
                    extension_index
                );
            }

            let normalized_bytes = &self.bytes[*cursor..normalized_end];
            let normalized_suffix = if mode.should_validate() {
                std::str::from_utf8(normalized_bytes).wrap_err_with(|| {
                    format!(
                        "Invalid UTF-8 normalized extension suffix payload at index {extension_index}"
                    )
                })?
            } else {
                // SAFETY: trusted query parsing is only used for search indexes
                // written by this binary, which serializes normalized suffixes
                // from valid Rust `str` values.
                unsafe { std::str::from_utf8_unchecked(normalized_bytes) }
            };

            extension_suffixes.push(SearchIndexExtensionSuffixView { normalized_suffix });
            *cursor = normalized_end;
        }

        Ok(Arc::<[SearchIndexExtensionSuffixView<'a>]>::from(
            extension_suffixes,
        ))
    }

    fn parse_trigrams(
        &self,
        cursor: &mut usize,
        trigram_count: usize,
    ) -> eyre::Result<Arc<[[u8; SEARCH_INDEX_TRIGRAM_LEN]]>> {
        let mut trigrams = Vec::with_capacity(trigram_count);
        for trigram_index in 0..trigram_count {
            if self.bytes.len() < *cursor + SEARCH_INDEX_TRIGRAM_LEN {
                bail!(
                    "Corrupt search index: truncated trigram payload at index {}",
                    trigram_index
                );
            }

            let trigram = [
                self.bytes[*cursor],
                self.bytes[*cursor + 1],
                self.bytes[*cursor + 2],
            ];
            trigrams.push(trigram);
            *cursor += SEARCH_INDEX_TRIGRAM_LEN;
        }

        Ok(Arc::<[[u8; SEARCH_INDEX_TRIGRAM_LEN]]>::from(trigrams))
    }
    pub(super) fn read_u32(bytes: &[u8], cursor: &mut usize) -> u32 {
        let value = Self::read_u32_at(bytes, *cursor);
        *cursor += 4;
        value
    }
    pub(super) fn read_u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    }
}

#[cfg(test)]
mod tests;
