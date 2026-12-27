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

pub mod bracketed_tokens;
mod cached_search_index_layout;
mod extension_byte_span;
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
mod search_index_terminal_record;
mod segment_byte_span;
mod staged_temp_file_guard;

pub use cached_search_index_layout::CachedSearchIndexLayout;
use extension_byte_span::ExtensionByteSpan;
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
use search_index_terminal_record::SearchIndexTerminalRecord;
use segment_byte_span::SegmentByteSpan;
use staged_temp_file_guard::StagedTempFileGuard;

const SEARCH_INDEX_BODY_PREFIX_LEN: usize = 14 * 4;
const SEARCH_INDEX_SEGMENT_LEN_PREFIX: usize = 4 + 4;
const SEARCH_INDEX_EXTENSION_SUFFIX_LEN_PREFIX: usize = 4;
const SEARCH_INDEX_TRIGRAM_LEN: usize = 3;
const SEARCH_INDEX_NODE_LEN: usize = 4 + 4;
const SEARCH_INDEX_TERMINAL_LEN: usize = 4 + 1 + 8 + 8 + 8;
const SEARCH_INDEX_POSTING_RANGE_LEN: usize = 4 + 4;
const SEARCH_INDEX_POSTING_ROW_LEN: usize = 4;
const SEARCH_INDEX_FRN_ENTRY_LEN: usize = 8 + 4;
const NO_PARENT_NODE: u32 = u32::MAX;
const TERMINAL_FLAG_DELETED: u8 = 1 << 0;
const TERMINAL_FLAG_HAS_FRN: u8 = 1 << 1;
const TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS: u8 = 1 << 2;
const TERMINAL_FLAG_HAS_SIZE_BYTES: u8 = 1 << 3;
const TERMINAL_FLAGS_MASK: u8 = TERMINAL_FLAG_DELETED
    | TERMINAL_FLAG_HAS_FRN
    | TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS
    | TERMINAL_FLAG_HAS_SIZE_BYTES;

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
        let layout = self.parse_cached_layout(ParseMode::Validated)?;
        ParsedSearchIndex::from_cached_layout(self.bytes, layout)
    }

    /// # Errors
    ///
    /// Returns an error if the index header/body prefix or segment payloads are
    /// truncated or malformed. This skips the expensive full-table structural
    /// validation passes and is intended for trusted query-time reads of
    /// search indexes written by this binary.
    pub fn parse_trusted_for_query(&self) -> eyre::Result<ParsedSearchIndex<'a>> {
        let layout = self.parse_cached_layout(ParseMode::Trusted)?;
        ParsedSearchIndex::from_cached_layout(self.bytes, layout)
    }

    /// Parse and return a lifetime-free [`CachedSearchIndexLayout`] suitable for caching across
    /// repeated queries on the same mapped index buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the index header, body prefix, or table bounds are malformed.
    pub fn parse_trusted_layout(&self) -> eyre::Result<CachedSearchIndexLayout> {
        self.parse_cached_layout(ParseMode::Trusted)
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
        Ok(self.parse()?.row_views())
    }

    /// # Errors
    ///
    /// Returns an error if the index body cannot be parsed or `row_index` is
    /// out of bounds.
    pub fn row_view(&self, row_index: usize) -> eyre::Result<SearchIndexPathRowView<'a>> {
        self.parse()?.row_view(row_index)
    }

    /// # Errors
    ///
    /// Returns an error if the index body cannot be parsed.
    pub fn trie(&self) -> eyre::Result<&'a ZeroTriePerfectHash<[u8]>> {
        Ok(self.parse()?.trie())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "parsing keeps the sequential section cursor and layout verification in one visible procedure"
    )]
    fn parse_cached_layout(&self, mode: ParseMode) -> eyre::Result<CachedSearchIndexLayout> {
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
        let segment_spans = {
            let _span = info_span!("parse_search_index_segments").entered();
            self.parse_segment_spans(&mut cursor, body_prefix.segment_count, mode)?
        };
        let extension_spans = {
            let _span = info_span!("parse_search_index_extensions").entered();
            self.parse_extension_spans(&mut cursor, body_prefix.extension_count, mode)?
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
                    normalized_segments: body_prefix.normalized_segment_count,
                    extensions: body_prefix.extension_count,
                    trigrams: body_prefix.trigram_count,
                    bracketed_tokens: body_prefix.bracketed_token_count,
                    path_nodes: body_prefix.path_node_count,
                    terminals: terminal_count,
                    posting_row_ids: body_prefix.posting_row_id_count,
                    normalized_segment_ids: body_prefix.normalized_segment_id_count,
                    extension_posting_row_ids: body_prefix.extension_posting_row_id_count,
                    trigram_posting_segment_ids: body_prefix.trigram_posting_segment_id_count,
                    bracketed_token_posting_row_ids: body_prefix
                        .bracketed_token_posting_row_id_count,
                    frn_entries: body_prefix.frn_entry_count,
                },
            )?
        };
        if layout.end != self.bytes.len() {
            bail!(
                "Corrupt search index: expected {} bytes total from encoded section counts, found {}",
                layout.end,
                self.bytes.len()
            );
        }

        if mode.should_validate() {
            layout.validate(
                self.bytes,
                &body_prefix,
                terminal_count,
                segment_spans.len(),
            )?;
        }

        Ok(CachedSearchIndexLayout {
            expected_bytes_len: self.bytes.len(),
            trie_start: body_prefix.trie_start,
            trie_len: body_prefix.trie_len,
            bracketed_token_trie_start: body_prefix.bracketed_token_trie_start,
            bracketed_token_trie_len: body_prefix.bracketed_token_trie_len,
            segment_spans,
            extension_spans,
            trigrams,
            normalized_segment_count: body_prefix.normalized_segment_count,
            bracketed_token_count: body_prefix.bracketed_token_count,
            path_node_offset: layout.path_node,
            terminal_offset: layout.terminal,
            terminal_count,
            posting_range_offset: layout.posting_range,
            posting_row_id_offset: layout.posting_row_id,
            posting_row_id_count: body_prefix.posting_row_id_count,
            normalized_segment_range_offset: layout.normalized_segment_range,
            normalized_segment_id_offset: layout.normalized_segment_id,
            normalized_segment_id_count: body_prefix.normalized_segment_id_count,
            extension_posting_range_offset: layout.extension_posting_range,
            extension_posting_row_id_offset: layout.extension_posting_row_id,
            extension_posting_row_id_count: body_prefix.extension_posting_row_id_count,
            trigram_posting_range_offset: layout.trigram_posting_range,
            trigram_posting_segment_id_offset: layout.trigram_posting_segment_id,
            trigram_posting_segment_id_count: body_prefix.trigram_posting_segment_id_count,
            bracketed_token_posting_range_offset: layout.bracketed_token_posting_range,
            bracketed_token_posting_row_id_offset: layout.bracketed_token_posting_row_id,
            bracketed_token_posting_row_id_count: body_prefix.bracketed_token_posting_row_id_count,
            frn_index_offset: layout.frn_index,
            frn_entry_count: body_prefix.frn_entry_count,
        })
    }

    fn parse_segment_spans(
        &self,
        cursor: &mut usize,
        segment_count: usize,
        mode: ParseMode,
    ) -> eyre::Result<Arc<[SegmentByteSpan]>> {
        let mut segments = Vec::with_capacity(segment_count);
        for segment_index in 0..segment_count {
            if self.bytes.len() < *cursor + SEARCH_INDEX_SEGMENT_LEN_PREFIX {
                bail!(
                    "Corrupt search index: truncated segment header at segment {}",
                    segment_index
                );
            }

            let display_len = Self::read_u32(self.bytes, cursor);
            let normalized_len = Self::read_u32(self.bytes, cursor);
            let display_start = *cursor;
            let display_end = display_start + display_len as usize;
            let normalized_end = display_end + normalized_len as usize;
            if normalized_end > self.bytes.len() {
                bail!(
                    "Corrupt search index: truncated segment payload at segment {}",
                    segment_index
                );
            }

            if mode.should_validate() {
                std::str::from_utf8(&self.bytes[display_start..display_end]).wrap_err_with(
                    || format!("Invalid UTF-8 display segment payload at segment {segment_index}"),
                )?;
                std::str::from_utf8(&self.bytes[display_end..normalized_end]).wrap_err_with(
                    || {
                        format!(
                            "Invalid UTF-8 normalized segment payload at segment {segment_index}"
                        )
                    },
                )?;
            }
            segments.push(SegmentByteSpan {
                display_start,
                display_len,
                normalized_len,
            });
            *cursor = normalized_end;
        }

        Ok(Arc::<[SegmentByteSpan]>::from(segments))
    }

    fn parse_extension_spans(
        &self,
        cursor: &mut usize,
        extension_count: usize,
        mode: ParseMode,
    ) -> eyre::Result<Arc<[ExtensionByteSpan]>> {
        let mut extension_suffixes = Vec::with_capacity(extension_count);
        for extension_index in 0..extension_count {
            if self.bytes.len() < *cursor + SEARCH_INDEX_EXTENSION_SUFFIX_LEN_PREFIX {
                bail!(
                    "Corrupt search index: truncated extension suffix header at index {}",
                    extension_index
                );
            }

            let normalized_len = Self::read_u32(self.bytes, cursor);
            let normalized_start = *cursor;
            let normalized_end = normalized_start + normalized_len as usize;
            if normalized_end > self.bytes.len() {
                bail!(
                    "Corrupt search index: truncated extension suffix payload at index {}",
                    extension_index
                );
            }

            if mode.should_validate() {
                std::str::from_utf8(&self.bytes[normalized_start..normalized_end]).wrap_err_with(
                    || {
                        format!(
                            "Invalid UTF-8 normalized extension suffix payload at index {extension_index}"
                        )
                    },
                )?;
            }

            extension_suffixes.push(ExtensionByteSpan {
                normalized_start,
                normalized_len,
            });
            *cursor = normalized_end;
        }

        Ok(Arc::<[ExtensionByteSpan]>::from(extension_suffixes))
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

    pub(super) fn read_u64_at(bytes: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ])
    }

    pub(super) fn read_i64_at(bytes: &[u8], offset: usize) -> i64 {
        i64::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ])
    }
}

#[cfg(test)]
mod tests;
