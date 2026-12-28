use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_TRIGRAM_LEN;
use super::SearchIndexNodeRecord;
use super::SearchIndexTerminalRecord;
use super::TERMINAL_FLAG_DELETED;
use super::TERMINAL_FLAG_HAS_FRN;
use super::TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS;
use super::TERMINAL_FLAG_HAS_SIZE_BYTES;
use super::bracketed_tokens::for_each_bracketed_token;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_HEADER_LEN;
use eyre::Context;
use eyre::bail;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellationScope;
use tracing::info_span;
use zerotrie::ZeroTriePerfectHash;

/// Deduplicated path components, terminal paths, and inverted lookup lists ready to encode.
#[derive(Debug)]
pub(super) struct SearchIndexSerializationTables {
    segment_entries: Vec<(String, String)>,
    postings_by_segment: Vec<Vec<u32>>,
    segment_ids_by_normalized: Vec<Vec<u32>>,
    extension_postings_by_suffix: BTreeMap<String, Vec<u32>>,
    trigram_postings_by_trigram: BTreeMap<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>,
    bracketed_token_postings: Vec<Vec<u32>>,
    trie_bytes: Vec<u8>,
    bracketed_token_trie_bytes: Vec<u8>,
    path_nodes: Vec<SearchIndexNodeRecord>,
    terminals: Vec<SearchIndexTerminalRecord>,
    frn_entries: Vec<(u64, u32)>,
}

impl SearchIndexSerializationTables {
    #[expect(
        clippy::too_many_lines,
        reason = "collect builds all correlated index tables in a single row pass"
    )]
    pub(super) fn collect_with_progress(
        rows: &[SearchIndexPathRow],
        cancel: Option<&CancellationScope>,
        on_progress: &mut dyn FnMut(u64, u64, Option<&'static str>),
    ) -> eyre::Result<Self> {
        let mut segment_ids_by_display = HashMap::<String, u32>::new();
        let mut segment_entries = Vec::<(String, String)>::new();
        let mut postings_by_segment = Vec::<Vec<u32>>::new();
        let mut segment_ids_by_normalized_map = BTreeMap::<String, Vec<u32>>::new();
        let mut extension_postings_by_suffix = BTreeMap::<String, Vec<u32>>::new();
        let mut trigram_postings_by_trigram =
            BTreeMap::<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>::new();
        let mut bracketed_token_postings_map = BTreeMap::<String, Vec<u32>>::new();
        let mut path_nodes = Vec::<SearchIndexNodeRecord>::new();
        let mut terminals = Vec::<SearchIndexTerminalRecord>::with_capacity(rows.len());
        let mut frn_entries = Vec::<(u64, u32)>::new();

        let total_rows = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        on_progress(0, total_rows, Some("indexing rows"));
        let mut last_report = Instant::now();

        for (row_number, row) in rows.iter().enumerate() {
            if row_number.is_multiple_of(256)
                && let Some(cancel) = cancel
            {
                cancel.bail_if_cancelled()?;
            }
            let row_index = u32::try_from(terminals.len()).wrap_err_with(|| {
                format!("Too many terminal rows to encode ({})", terminals.len())
            })?;
            let mut parent_node_index = NO_PARENT_NODE;
            let mut terminal_segment_id = None;
            let mut row_segment_ids = Vec::new();
            for segment in row
                .path
                .as_str()
                .split(['/', '\\'])
                .filter(|segment| !segment.is_empty())
            {
                let segment_id = if let Some(existing_id) = segment_ids_by_display.get(segment) {
                    *existing_id
                } else {
                    let normalized = segment.to_lowercase();
                    let segment_id = u32::try_from(segment_entries.len()).wrap_err_with(|| {
                        format!(
                            "Too many unique path segments to encode ({})",
                            segment_entries.len()
                        )
                    })?;
                    segment_ids_by_normalized_map
                        .entry(normalized.clone())
                        .or_default()
                        .push(segment_id);
                    for trigram in Self::normalized_trigrams(&normalized) {
                        trigram_postings_by_trigram
                            .entry(trigram)
                            .or_default()
                            .push(segment_id);
                    }
                    segment_entries.push((segment.to_owned(), normalized));
                    postings_by_segment.push(Vec::new());
                    segment_ids_by_display.insert(segment.to_owned(), segment_id);
                    segment_id
                };

                row_segment_ids.push(segment_id);
                terminal_segment_id = Some(segment_id);

                let node_index = u32::try_from(path_nodes.len()).wrap_err_with(|| {
                    format!("Too many path nodes to encode ({})", path_nodes.len())
                })?;
                path_nodes.push(SearchIndexNodeRecord {
                    segment_id,
                    parent_node_index,
                });
                parent_node_index = node_index;
            }

            if parent_node_index == NO_PARENT_NODE {
                bail!("Cannot encode empty path into search index");
            }

            row_segment_ids.sort_unstable();
            row_segment_ids.dedup();
            for &segment_id in &row_segment_ids {
                postings_by_segment[segment_id as usize].push(row_index);
            }

            if let Some(terminal_segment_id) = terminal_segment_id {
                let normalized_terminal = &segment_entries[terminal_segment_id as usize].1;
                Self::record_terminal_extension(
                    normalized_terminal,
                    row_index,
                    &mut extension_postings_by_suffix,
                );
                Self::record_terminal_bracketed_tokens(
                    normalized_terminal,
                    row_index,
                    &mut bracketed_token_postings_map,
                );
            }

            if let Some(frn) = row.frn {
                frn_entries.push((frn, row_index));
            }
            terminals.push(SearchIndexTerminalRecord {
                terminal_node_index: parent_node_index,
                has_deleted_entries: row.has_deleted_entries,
                frn: row.frn,
                modified_unix_ms: row.modified_unix_ms,
                size_bytes: row.size_bytes,
            });

            if row_number.is_multiple_of(8_192) {
                let now = Instant::now();
                if now.duration_since(last_report) >= Duration::from_millis(60) {
                    last_report = now;
                    on_progress(
                        u64::try_from(row_number + 1).unwrap_or(total_rows),
                        total_rows,
                        Some("indexing rows"),
                    );
                }
            }
        }

        on_progress(total_rows, total_rows, Some("sorting postings"));
        frn_entries.sort_unstable();

        for row_ids in extension_postings_by_suffix.values_mut() {
            row_ids.sort_unstable();
            row_ids.dedup();
        }
        for segment_ids in trigram_postings_by_trigram.values_mut() {
            segment_ids.sort_unstable();
            segment_ids.dedup();
        }

        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        on_progress(total_rows, total_rows, Some("building segment trie"));
        let (trie_bytes, segment_ids_by_normalized) =
            Self::build_trie_and_postings(segment_ids_by_normalized_map);

        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        on_progress(total_rows, total_rows, Some("building token trie"));
        let (bracketed_token_trie_bytes, bracketed_token_postings) =
            Self::build_trie_and_postings(bracketed_token_postings_map);

        Ok(Self {
            segment_entries,
            postings_by_segment,
            segment_ids_by_normalized,
            extension_postings_by_suffix,
            trigram_postings_by_trigram,
            bracketed_token_postings,
            trie_bytes,
            bracketed_token_trie_bytes,
            path_nodes,
            terminals,
            frn_entries,
        })
    }

    fn build_trie_and_postings(entries: BTreeMap<String, Vec<u32>>) -> (Vec<u8>, Vec<Vec<u32>>) {
        let mut trie_entries = BTreeMap::<Vec<u8>, usize>::new();
        let mut postings = Vec::with_capacity(entries.len());
        for (index, (key, mut ids)) in entries.into_iter().enumerate() {
            ids.sort_unstable();
            ids.dedup();
            trie_entries.insert(key.into_bytes(), index);
            postings.push(ids);
        }
        let trie: ZeroTriePerfectHash<Vec<u8>> = trie_entries.into_iter().collect();
        (trie.into_store(), postings)
    }

    fn record_terminal_extension(
        normalized_terminal: &str,
        row_index: u32,
        extension_postings_by_suffix: &mut BTreeMap<String, Vec<u32>>,
    ) {
        if let Some(normalized_suffix) = normalized_terminal
            .rfind('.')
            .filter(|&dot| dot + 1 < normalized_terminal.len())
            .map(|dot| &normalized_terminal[dot..])
        {
            extension_postings_by_suffix
                .entry(normalized_suffix.to_owned())
                .or_default()
                .push(row_index);
        }
    }

    fn record_terminal_bracketed_tokens(
        normalized_terminal: &str,
        row_index: u32,
        bracketed_token_postings: &mut BTreeMap<String, Vec<u32>>,
    ) {
        if !normalized_terminal.contains('[') {
            return;
        }
        for_each_bracketed_token(normalized_terminal, |token| {
            let entry = bracketed_token_postings
                .entry(token.to_owned())
                .or_default();
            if entry.last().copied() != Some(row_index) {
                entry.push(row_index);
            }
        });
    }

    #[expect(
        clippy::too_many_lines,
        reason = "serialization writes the fixed on-disk table layout in order"
    )]
    pub(super) fn into_bytes(
        self,
        mut header: SearchIndexHeader,
        row_count: usize,
        state_bytes: &[u8],
    ) -> eyre::Result<Vec<u8>> {
        let Self {
            segment_entries,
            postings_by_segment,
            segment_ids_by_normalized,
            extension_postings_by_suffix,
            trigram_postings_by_trigram,
            bracketed_token_postings,
            trie_bytes,
            bracketed_token_trie_bytes,
            path_nodes,
            terminals,
            frn_entries,
        } = self;

        let segment_count: u32 = segment_entries.len().try_into().wrap_err_with(|| {
            format!(
                "Too many unique path segments to encode ({})",
                segment_entries.len()
            )
        })?;
        let normalized_segment_count: u32 = segment_ids_by_normalized
            .len()
            .try_into()
            .wrap_err_with(|| {
                format!(
                    "Too many unique normalized path segments to encode ({})",
                    segment_ids_by_normalized.len()
                )
            })?;
        let extension_count: u32 = extension_postings_by_suffix
            .len()
            .try_into()
            .wrap_err_with(|| {
                format!(
                    "Too many unique extension suffixes to encode ({})",
                    extension_postings_by_suffix.len()
                )
            })?;
        let trigram_count: u32 =
            trigram_postings_by_trigram
                .len()
                .try_into()
                .wrap_err_with(|| {
                    format!(
                        "Too many unique trigrams to encode ({})",
                        trigram_postings_by_trigram.len()
                    )
                })?;
        let bracketed_token_count: u32 =
            bracketed_token_postings
                .len()
                .try_into()
                .wrap_err_with(|| {
                    format!(
                        "Too many unique bracketed tokens to encode ({})",
                        bracketed_token_postings.len()
                    )
                })?;
        let path_node_count: u32 = path_nodes
            .len()
            .try_into()
            .wrap_err_with(|| format!("Too many path nodes to encode ({})", path_nodes.len()))?;
        let trie_len: u32 = trie_bytes.len().try_into().wrap_err_with(|| {
            format!(
                "Segment trie too large to encode ({} bytes)",
                trie_bytes.len()
            )
        })?;
        let bracketed_token_trie_len: u32 = bracketed_token_trie_bytes
            .len()
            .try_into()
            .wrap_err_with(|| {
                format!(
                    "Bracketed-token trie too large to encode ({} bytes)",
                    bracketed_token_trie_bytes.len()
                )
            })?;
        let posting_row_id_count: u32 = postings_by_segment
            .iter()
            .map(Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many segment posting row ids to encode")?;
        let normalized_segment_id_count: u32 = segment_ids_by_normalized
            .iter()
            .map(Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many normalized segment ids to encode")?;
        let extension_posting_row_id_count: u32 = extension_postings_by_suffix
            .values()
            .map(Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many extension posting row ids to encode")?;
        let trigram_posting_segment_id_count: u32 = trigram_postings_by_trigram
            .values()
            .map(Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many trigram posting segment ids to encode")?;
        let bracketed_token_posting_row_id_count: u32 = bracketed_token_postings
            .iter()
            .map(Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many bracketed-token posting row ids to encode")?;
        let frn_entry_count: u32 = frn_entries
            .len()
            .try_into()
            .wrap_err_with(|| format!("Too many FRN entries to encode ({})", frn_entries.len()))?;

        header.state_len = u64::try_from(state_bytes.len())?;
        let capacity = row_count
            .checked_mul(48)
            .and_then(|length| length.checked_add(SEARCH_INDEX_HEADER_LEN))
            .and_then(|length| length.checked_add(state_bytes.len()))
            .ok_or_else(|| eyre::eyre!("Search index allocation length overflow"))?;
        let mut bytes = Vec::with_capacity(capacity);
        header.extend_vec(&mut bytes)?;
        bytes.extend_from_slice(state_bytes);
        bytes.extend_from_slice(&segment_count.to_le_bytes());
        bytes.extend_from_slice(&normalized_segment_count.to_le_bytes());
        bytes.extend_from_slice(&extension_count.to_le_bytes());
        bytes.extend_from_slice(&trigram_count.to_le_bytes());
        bytes.extend_from_slice(&bracketed_token_count.to_le_bytes());
        bytes.extend_from_slice(&path_node_count.to_le_bytes());
        bytes.extend_from_slice(&trie_len.to_le_bytes());
        bytes.extend_from_slice(&bracketed_token_trie_len.to_le_bytes());
        bytes.extend_from_slice(&posting_row_id_count.to_le_bytes());
        bytes.extend_from_slice(&normalized_segment_id_count.to_le_bytes());
        bytes.extend_from_slice(&extension_posting_row_id_count.to_le_bytes());
        bytes.extend_from_slice(&trigram_posting_segment_id_count.to_le_bytes());
        bytes.extend_from_slice(&bracketed_token_posting_row_id_count.to_le_bytes());
        bytes.extend_from_slice(&frn_entry_count.to_le_bytes());
        bytes.extend_from_slice(&trie_bytes);
        bytes.extend_from_slice(&bracketed_token_trie_bytes);

        info_span!("serialize_search_index_segments", count = segment_count)
            .in_scope(|| Self::serialize_segment_entries(&mut bytes, &segment_entries))?;
        info_span!("serialize_search_index_extensions", count = extension_count).in_scope(
            || Self::serialize_extension_suffix_entries(&mut bytes, &extension_postings_by_suffix),
        )?;
        info_span!("serialize_search_index_trigrams", count = trigram_count).in_scope(|| {
            Self::serialize_trigram_entries(&mut bytes, &trigram_postings_by_trigram);
        });
        info_span!("serialize_search_index_path_nodes", count = path_node_count).in_scope(|| {
            Self::serialize_path_nodes(&mut bytes, &path_nodes);
        });
        info_span!("serialize_search_index_terminals", count = terminals.len()).in_scope(|| {
            Self::serialize_terminals(&mut bytes, &terminals);
        });
        info_span!("serialize_search_index_postings", posting_row_id_count).in_scope(|| {
            Self::serialize_u32_posting_slices(
                &mut bytes,
                postings_by_segment.iter().map(Vec::as_slice),
                posting_row_id_count,
                "segment",
            )
        })?;
        info_span!(
            "serialize_search_index_normalized_segments",
            normalized_segment_id_count
        )
        .in_scope(|| {
            Self::serialize_u32_posting_slices(
                &mut bytes,
                segment_ids_by_normalized.iter().map(Vec::as_slice),
                normalized_segment_id_count,
                "normalized segment",
            )
        })?;
        info_span!(
            "serialize_search_index_extension_postings",
            extension_posting_row_id_count
        )
        .in_scope(|| {
            Self::serialize_u32_posting_slices(
                &mut bytes,
                extension_postings_by_suffix.values().map(Vec::as_slice),
                extension_posting_row_id_count,
                "extension suffix",
            )
        })?;
        info_span!(
            "serialize_search_index_trigram_postings",
            trigram_posting_segment_id_count
        )
        .in_scope(|| {
            Self::serialize_u32_posting_slices(
                &mut bytes,
                trigram_postings_by_trigram.values().map(Vec::as_slice),
                trigram_posting_segment_id_count,
                "trigram",
            )
        })?;
        info_span!(
            "serialize_search_index_bracketed_token_postings",
            bracketed_token_posting_row_id_count
        )
        .in_scope(|| {
            Self::serialize_u32_posting_slices(
                &mut bytes,
                bracketed_token_postings.iter().map(Vec::as_slice),
                bracketed_token_posting_row_id_count,
                "bracketed token",
            )
        })?;
        info_span!("serialize_search_index_frn_index", count = frn_entry_count).in_scope(|| {
            for &(frn, row_index) in &frn_entries {
                bytes.extend_from_slice(&frn.to_le_bytes());
                bytes.extend_from_slice(&row_index.to_le_bytes());
            }
        });

        Ok(bytes)
    }

    fn serialize_segment_entries(
        bytes: &mut Vec<u8>,
        segment_entries: &[(String, String)],
    ) -> eyre::Result<()> {
        for (display, normalized) in segment_entries {
            let display_bytes = display.as_bytes();
            let normalized_bytes = normalized.as_bytes();
            let display_len: u32 = display_bytes.len().try_into().wrap_err_with(|| {
                format!(
                    "Segment display text too long to encode ({} bytes)",
                    display_bytes.len()
                )
            })?;
            let normalized_len: u32 = normalized_bytes.len().try_into().wrap_err_with(|| {
                format!(
                    "Segment normalized text too long to encode ({} bytes)",
                    normalized_bytes.len()
                )
            })?;

            bytes.extend_from_slice(&display_len.to_le_bytes());
            bytes.extend_from_slice(&normalized_len.to_le_bytes());
            bytes.extend_from_slice(display_bytes);
            bytes.extend_from_slice(normalized_bytes);
        }

        Ok(())
    }

    fn serialize_extension_suffix_entries(
        bytes: &mut Vec<u8>,
        extension_postings_by_suffix: &BTreeMap<String, Vec<u32>>,
    ) -> eyre::Result<()> {
        for normalized_suffix in extension_postings_by_suffix.keys() {
            let normalized_bytes = normalized_suffix.as_bytes();
            let normalized_len: u32 = normalized_bytes.len().try_into().wrap_err_with(|| {
                format!(
                    "Extension suffix text too long to encode ({} bytes)",
                    normalized_bytes.len()
                )
            })?;

            bytes.extend_from_slice(&normalized_len.to_le_bytes());
            bytes.extend_from_slice(normalized_bytes);
        }

        Ok(())
    }

    fn serialize_trigram_entries(
        bytes: &mut Vec<u8>,
        trigram_postings_by_trigram: &BTreeMap<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>,
    ) {
        for trigram in trigram_postings_by_trigram.keys() {
            bytes.extend_from_slice(trigram);
        }
    }

    fn serialize_path_nodes(bytes: &mut Vec<u8>, path_nodes: &[SearchIndexNodeRecord]) {
        for node in path_nodes {
            bytes.extend_from_slice(&node.segment_id.to_le_bytes());
            bytes.extend_from_slice(&node.parent_node_index.to_le_bytes());
        }
    }

    fn serialize_terminals(bytes: &mut Vec<u8>, terminals: &[SearchIndexTerminalRecord]) {
        for terminal in terminals {
            let mut flags = u8::from(terminal.has_deleted_entries) * TERMINAL_FLAG_DELETED;
            if terminal.frn.is_some() {
                flags |= TERMINAL_FLAG_HAS_FRN;
            }
            if terminal.modified_unix_ms.is_some() {
                flags |= TERMINAL_FLAG_HAS_MODIFIED_UNIX_MS;
            }
            if terminal.size_bytes.is_some() {
                flags |= TERMINAL_FLAG_HAS_SIZE_BYTES;
            }
            bytes.extend_from_slice(&terminal.terminal_node_index.to_le_bytes());
            bytes.push(flags);
            bytes.extend_from_slice(&terminal.frn.unwrap_or(0).to_le_bytes());
            bytes.extend_from_slice(&terminal.modified_unix_ms.unwrap_or(0).to_le_bytes());
            bytes.extend_from_slice(&terminal.size_bytes.unwrap_or(0).to_le_bytes());
        }
    }

    fn serialize_u32_posting_slices<'a>(
        bytes: &mut Vec<u8>,
        posting_lists: impl Iterator<Item = &'a [u32]>,
        total_ids: u32,
        entry_kind: &str,
    ) -> eyre::Result<()> {
        let mut posting_ids = Vec::with_capacity(total_ids as usize);
        for postings in posting_lists {
            let posting_start: u32 = posting_ids.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many {entry_kind} posting ids to encode ({})",
                    posting_ids.len()
                )
            })?;
            let posting_len: u32 = postings.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many postings for one {entry_kind} to encode ({})",
                    postings.len()
                )
            })?;

            bytes.extend_from_slice(&posting_start.to_le_bytes());
            bytes.extend_from_slice(&posting_len.to_le_bytes());
            posting_ids.extend_from_slice(postings);
        }

        for id in posting_ids {
            bytes.extend_from_slice(&id.to_le_bytes());
        }

        Ok(())
    }

    fn normalized_trigrams(normalized: &str) -> Vec<[u8; SEARCH_INDEX_TRIGRAM_LEN]> {
        let mut trigrams = normalized
            .as_bytes()
            .windows(SEARCH_INDEX_TRIGRAM_LEN)
            .map(|window| [window[0], window[1], window[2]])
            .collect::<Vec<_>>();
        trigrams.sort_unstable();
        trigrams.dedup();
        trigrams
    }
}
