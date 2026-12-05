use super::NO_PARENT_NODE;
use super::SEARCH_INDEX_TRIGRAM_LEN;
use super::SearchIndexNodeRecord;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_HEADER_LEN;
use eyre::Context;
use eyre::bail;
use std::collections::BTreeMap;
use std::collections::HashMap;
use teamy_cancellation::CancellationScope;
use tracing::info_span;
use zerotrie::ZeroTriePerfectHash;

/// Deduplicated path components, terminal paths, and inverted lookup lists ready to encode.
#[derive(Debug)]
pub(super) struct SearchIndexSerializationTables {
    segment_entries: Vec<(String, String)>,
    postings_by_segment: Vec<Vec<u32>>,
    extension_postings_by_suffix: BTreeMap<String, Vec<u32>>,
    trigram_postings_by_trigram: BTreeMap<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>,
    trie_bytes: Vec<u8>,
    path_nodes: Vec<SearchIndexNodeRecord>,
    terminals: Vec<(u32, bool)>,
}

impl SearchIndexSerializationTables {
    pub(super) fn collect(
        rows: &[SearchIndexPathRow],
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<Self> {
        let mut segment_ids_by_display = HashMap::<String, u32>::new();
        let mut segment_entries = Vec::<(String, String)>::new();
        let mut postings_by_segment = Vec::<Vec<u32>>::new();
        let mut extension_postings_by_suffix = BTreeMap::<String, Vec<u32>>::new();
        let mut trigram_postings_by_trigram =
            BTreeMap::<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>::new();
        let mut normalized_trie_entries = BTreeMap::<Vec<u8>, usize>::new();
        let mut path_nodes = Vec::<SearchIndexNodeRecord>::new();
        let mut terminals = Vec::<(u32, bool)>::with_capacity(rows.len());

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
                    normalized_trie_entries
                        .entry(normalized.as_bytes().to_vec())
                        .or_insert(segment_id as usize);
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
                Self::record_terminal_extension(
                    &segment_entries[terminal_segment_id as usize].1,
                    row_index,
                    &mut extension_postings_by_suffix,
                );
            }

            terminals.push((parent_node_index, row.has_deleted_entries));
        }

        for row_ids in extension_postings_by_suffix.values_mut() {
            row_ids.sort_unstable();
            row_ids.dedup();
        }

        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        let trie: ZeroTriePerfectHash<Vec<u8>> = normalized_trie_entries.into_iter().collect();
        Ok(SearchIndexSerializationTables {
            segment_entries,
            postings_by_segment,
            extension_postings_by_suffix,
            trigram_postings_by_trigram,
            trie_bytes: trie.into_store(),
            path_nodes,
            terminals,
        })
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
        let SearchIndexSerializationTables {
            segment_entries,
            postings_by_segment,
            extension_postings_by_suffix,
            trigram_postings_by_trigram,
            trie_bytes,
            path_nodes,
            terminals,
        } = self;

        let segment_count: u32 = segment_entries.len().try_into().wrap_err_with(|| {
            format!(
                "Too many unique path segments to encode ({})",
                segment_entries.len()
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
        let posting_row_id_count: u32 = postings_by_segment
            .iter()
            .map(std::vec::Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many segment posting row ids to encode")?;
        let extension_posting_row_id_count: u32 = extension_postings_by_suffix
            .values()
            .map(std::vec::Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many extension posting row ids to encode")?;
        let trigram_posting_segment_id_count: u32 = trigram_postings_by_trigram
            .values()
            .map(std::vec::Vec::len)
            .sum::<usize>()
            .try_into()
            .wrap_err("Too many trigram posting segment ids to encode")?;

        header.state_len = u64::try_from(state_bytes.len())?;
        let capacity = row_count
            .checked_mul(16)
            .and_then(|length| length.checked_add(SEARCH_INDEX_HEADER_LEN))
            .and_then(|length| length.checked_add(state_bytes.len()))
            .ok_or_else(|| eyre::eyre!("Search index allocation length overflow"))?;
        let mut bytes = Vec::with_capacity(capacity);
        header.extend_vec(&mut bytes)?;
        bytes.extend_from_slice(state_bytes);
        bytes.extend_from_slice(&segment_count.to_le_bytes());
        bytes.extend_from_slice(&extension_count.to_le_bytes());
        bytes.extend_from_slice(&trigram_count.to_le_bytes());
        bytes.extend_from_slice(&path_node_count.to_le_bytes());
        bytes.extend_from_slice(&trie_len.to_le_bytes());
        bytes.extend_from_slice(&posting_row_id_count.to_le_bytes());
        bytes.extend_from_slice(&extension_posting_row_id_count.to_le_bytes());
        bytes.extend_from_slice(&trigram_posting_segment_id_count.to_le_bytes());
        bytes.extend_from_slice(&trie_bytes);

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
            Self::serialize_postings(&mut bytes, &postings_by_segment, posting_row_id_count)
        })?;
        info_span!(
            "serialize_search_index_extension_postings",
            extension_posting_row_id_count
        )
        .in_scope(|| {
            Self::serialize_extension_postings(
                &mut bytes,
                &extension_postings_by_suffix,
                extension_posting_row_id_count,
            )
        })?;
        info_span!(
            "serialize_search_index_trigram_postings",
            trigram_posting_segment_id_count
        )
        .in_scope(|| {
            Self::serialize_trigram_postings(
                &mut bytes,
                &trigram_postings_by_trigram,
                trigram_posting_segment_id_count,
            )
        })?;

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

    fn serialize_terminals(bytes: &mut Vec<u8>, terminals: &[(u32, bool)]) {
        for &(terminal_node_index, has_deleted_entries) in terminals {
            bytes.extend_from_slice(&terminal_node_index.to_le_bytes());
            bytes.extend_from_slice(&[u8::from(has_deleted_entries)]);
        }
    }

    fn serialize_postings(
        bytes: &mut Vec<u8>,
        postings_by_segment: &[Vec<u32>],
        posting_row_id_count: u32,
    ) -> eyre::Result<()> {
        let mut posting_row_ids = Vec::with_capacity(posting_row_id_count as usize);
        for postings in postings_by_segment {
            let posting_start: u32 = posting_row_ids.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many segment posting row ids to encode ({})",
                    posting_row_ids.len()
                )
            })?;
            let posting_len: u32 = postings.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many postings for one segment to encode ({})",
                    postings.len()
                )
            })?;

            bytes.extend_from_slice(&posting_start.to_le_bytes());
            bytes.extend_from_slice(&posting_len.to_le_bytes());
            posting_row_ids.extend(postings.iter().copied());
        }

        for row_id in posting_row_ids {
            bytes.extend_from_slice(&row_id.to_le_bytes());
        }

        Ok(())
    }

    fn serialize_extension_postings(
        bytes: &mut Vec<u8>,
        extension_postings_by_suffix: &BTreeMap<String, Vec<u32>>,
        extension_posting_row_id_count: u32,
    ) -> eyre::Result<()> {
        let mut posting_row_ids = Vec::with_capacity(extension_posting_row_id_count as usize);
        for postings in extension_postings_by_suffix.values() {
            let posting_start: u32 = posting_row_ids.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many extension posting row ids to encode ({})",
                    posting_row_ids.len()
                )
            })?;
            let posting_len: u32 = postings.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many postings for one extension suffix to encode ({})",
                    postings.len()
                )
            })?;

            bytes.extend_from_slice(&posting_start.to_le_bytes());
            bytes.extend_from_slice(&posting_len.to_le_bytes());
            posting_row_ids.extend(postings.iter().copied());
        }

        for row_id in posting_row_ids {
            bytes.extend_from_slice(&row_id.to_le_bytes());
        }

        Ok(())
    }

    fn serialize_trigram_postings(
        bytes: &mut Vec<u8>,
        trigram_postings_by_trigram: &BTreeMap<[u8; SEARCH_INDEX_TRIGRAM_LEN], Vec<u32>>,
        trigram_posting_segment_id_count: u32,
    ) -> eyre::Result<()> {
        let mut posting_segment_ids = Vec::with_capacity(trigram_posting_segment_id_count as usize);
        for postings in trigram_postings_by_trigram.values() {
            let posting_start: u32 = posting_segment_ids.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many trigram posting segment ids to encode ({})",
                    posting_segment_ids.len()
                )
            })?;
            let posting_len: u32 = postings.len().try_into().wrap_err_with(|| {
                format!(
                    "Too many postings for one trigram to encode ({})",
                    postings.len()
                )
            })?;

            bytes.extend_from_slice(&posting_start.to_le_bytes());
            bytes.extend_from_slice(&posting_len.to_le_bytes());
            posting_segment_ids.extend(postings.iter().copied());
        }

        for segment_id in posting_segment_ids {
            bytes.extend_from_slice(&segment_id.to_le_bytes());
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
