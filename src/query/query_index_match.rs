use crate::query::QueryRule;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use eyre::Context;
use tracing::info_span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MatchingRowIndices {
    MatchAll { row_count: u32 },
    RowIndices(Vec<u32>),
}

impl MatchingRowIndices {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::MatchAll { row_count } => *row_count == 0,
            Self::RowIndices(row_indices) => row_indices.is_empty(),
        }
    }

    #[must_use]
    pub(crate) fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::MatchAll { row_count: left }, Self::MatchAll { row_count: right }) => {
                debug_assert_eq!(left, right);
                Self::MatchAll {
                    row_count: left.min(right),
                }
            }
            (Self::MatchAll { .. }, Self::RowIndices(row_indices))
            | (Self::RowIndices(row_indices), Self::MatchAll { .. }) => {
                Self::RowIndices(row_indices)
            }
            (Self::RowIndices(left), Self::RowIndices(right)) => {
                if left.len() <= right.len() {
                    Self::RowIndices(intersect_sorted_ids_in_place(left, &right))
                } else {
                    Self::RowIndices(intersect_sorted_ids_in_place(right, &left))
                }
            }
        }
    }

    #[must_use]
    pub(crate) fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::MatchAll { row_count: left }, Self::MatchAll { row_count: right }) => {
                debug_assert_eq!(left, right);
                Self::MatchAll {
                    row_count: left.max(right),
                }
            }
            (Self::MatchAll { row_count }, Self::RowIndices(_))
            | (Self::RowIndices(_), Self::MatchAll { row_count }) => Self::MatchAll { row_count },
            (Self::RowIndices(left), Self::RowIndices(right)) => {
                Self::RowIndices(union_sorted_ids(&left, &right))
            }
        }
    }
}

pub fn matching_row_indices_for_rule(
    parsed_index: &ParsedSearchIndex<'_>,
    rule: &QueryRule,
) -> eyre::Result<MatchingRowIndices> {
    if rule.is_match_all() {
        let row_count = u32::try_from(parsed_index.row_count())
            .wrap_err("Parsed search index row count does not fit into u32")?;
        return Ok(MatchingRowIndices::MatchAll { row_count });
    }

    if let Some(normalized_suffix) = rule.normalized_extension_suffix() {
        return Ok(match parsed_index.extension_postings(normalized_suffix)? {
            Some(iter) => MatchingRowIndices::RowIndices(iter.collect()),
            None => MatchingRowIndices::RowIndices(Vec::new()),
        });
    }

    if let QueryRule::EqualsCaseInsensitive(needle) = rule {
        return exact_terminal_matching_row_indices(parsed_index, needle.normalized_str());
    }

    if rule.matches_only_terminal_segment() {
        return terminal_matching_row_indices_for_rule(parsed_index, rule);
    }

    let matching_segment_ids = matching_segment_ids_for_rule(parsed_index, rule)?;

    let mut row_indices = {
        let _span = info_span!("collect_matching_segment_postings").entered();
        let mut row_indices = Vec::new();

        for segment_id in matching_segment_ids {
            row_indices.extend(parsed_index.postings(segment_id)?);
        }

        row_indices
    };

    info_span!("normalize_matching_row_indices").in_scope(|| {
        row_indices.sort_unstable();
        row_indices.dedup();
    });

    Ok(MatchingRowIndices::RowIndices(row_indices))
}

fn exact_terminal_matching_row_indices(
    parsed_index: &ParsedSearchIndex<'_>,
    normalized_exact: &str,
) -> eyre::Result<MatchingRowIndices> {
    info_span!("match_exact_terminal_segment_via_trie").in_scope(|| {
        let Some(segment_ids) = parsed_index.segment_ids_for_normalized(normalized_exact)? else {
            return Ok(MatchingRowIndices::RowIndices(Vec::new()));
        };
        let mut row_indices = Vec::new();
        for segment_id in segment_ids {
            for row_index in parsed_index.postings(segment_id)? {
                if parsed_index.row_terminal_segment_id(row_index)? == segment_id {
                    row_indices.push(row_index);
                }
            }
        }
        row_indices.sort_unstable();
        row_indices.dedup();
        Ok(MatchingRowIndices::RowIndices(row_indices))
    })
}

fn terminal_matching_row_indices_for_rule(
    parsed_index: &ParsedSearchIndex<'_>,
    rule: &QueryRule,
) -> eyre::Result<MatchingRowIndices> {
    info_span!("match_query_rule_against_terminal_segments").in_scope(|| {
        let mut row_indices = Vec::new();

        for (row_index, row) in parsed_index.row_views().enumerate() {
            let row = row?;
            let Some(terminal_segment) = row.segment_views().next() else {
                continue;
            };

            if !rule.matches_normalized(terminal_segment.normalized) {
                continue;
            }

            let row_index = u32::try_from(row_index).wrap_err_with(|| {
                format!("Row index {row_index} does not fit into u32 for query results")
            })?;
            row_indices.push(row_index);
        }

        Ok(MatchingRowIndices::RowIndices(row_indices))
    })
}

fn matching_segment_ids_for_rule(
    parsed_index: &ParsedSearchIndex<'_>,
    rule: &QueryRule,
) -> eyre::Result<Vec<u32>> {
    if let Some(trigrams) = rule.normalized_contains_trigrams() {
        let candidate_segment_ids = {
            let _span = info_span!("collect_trigram_segment_candidates").entered();
            let mut trigram_metas = Vec::with_capacity(trigrams.len());
            for trigram in trigrams {
                let Some(meta) = parsed_index.trigram_posting_meta(trigram)? else {
                    return Ok(Vec::new());
                };
                trigram_metas.push(meta);
            }
            trigram_metas.sort_unstable_by_key(|&(_, posting_len)| posting_len);

            let mut metas = trigram_metas.into_iter();
            let Some((rarest_trigram_index, _)) = metas.next() else {
                return Ok(Vec::new());
            };
            let mut candidate_segment_ids = parsed_index
                .trigram_postings_by_index(rarest_trigram_index)?
                .collect::<Vec<_>>();

            for (trigram_index, _) in metas {
                if candidate_segment_ids.is_empty() {
                    return Ok(Vec::new());
                }
                let postings = parsed_index.trigram_postings_by_index(trigram_index)?;
                intersect_sorted_vec_with_iter_in_place(&mut candidate_segment_ids, postings);
            }

            candidate_segment_ids
        };

        return info_span!("filter_trigram_segment_candidates").in_scope(|| {
            let mut matching_segment_ids = Vec::with_capacity(candidate_segment_ids.len());

            for segment_id in candidate_segment_ids {
                let segment = parsed_index.segment(segment_id)?;
                if rule.matches_normalized(segment.normalized) {
                    matching_segment_ids.push(segment_id);
                }
            }

            Ok(matching_segment_ids)
        });
    }

    info_span!("match_query_rule_against_segments").in_scope(|| {
        let mut matching_segment_ids = Vec::new();

        for (segment_id, segment) in parsed_index.segment_views().enumerate() {
            if !rule.matches_normalized(segment.normalized) {
                continue;
            }

            let segment_id = u32::try_from(segment_id).wrap_err_with(|| {
                format!("Segment id {segment_id} does not fit into u32 for postings lookup")
            })?;
            matching_segment_ids.push(segment_id);
        }

        Ok(matching_segment_ids)
    })
}

fn intersect_sorted_vec_with_iter_in_place(
    left: &mut Vec<u32>,
    mut right: impl Iterator<Item = u32>,
) {
    let mut left_index = 0;
    let mut write_index = 0;
    let mut right_current = right.next();

    while left_index < left.len()
        && let Some(right_id) = right_current
    {
        match left[left_index].cmp(&right_id) {
            std::cmp::Ordering::Less => left_index += 1,
            std::cmp::Ordering::Greater => right_current = right.next(),
            std::cmp::Ordering::Equal => {
                left[write_index] = right_id;
                write_index += 1;
                left_index += 1;
                right_current = right.next();
            }
        }
    }

    left.truncate(write_index);
}

fn intersect_sorted_ids_in_place(mut left: Vec<u32>, right: &[u32]) -> Vec<u32> {
    let mut left_index = 0;
    let mut right_index = 0;
    let mut write_index = 0;

    while left_index < left.len() && right_index < right.len() {
        match left[left_index].cmp(&right[right_index]) {
            std::cmp::Ordering::Less => left_index += 1,
            std::cmp::Ordering::Greater => right_index += 1,
            std::cmp::Ordering::Equal => {
                left[write_index] = left[left_index];
                write_index += 1;
                left_index += 1;
                right_index += 1;
            }
        }
    }

    left.truncate(write_index);
    left
}

fn union_sorted_ids(left: &[u32], right: &[u32]) -> Vec<u32> {
    let mut left_index = 0;
    let mut right_index = 0;
    let mut union = Vec::with_capacity(left.len() + right.len());

    while left_index < left.len() && right_index < right.len() {
        match left[left_index].cmp(&right[right_index]) {
            std::cmp::Ordering::Less => {
                union.push(left[left_index]);
                left_index += 1;
            }
            std::cmp::Ordering::Greater => {
                union.push(right[right_index]);
                right_index += 1;
            }
            std::cmp::Ordering::Equal => {
                union.push(left[left_index]);
                left_index += 1;
                right_index += 1;
            }
        }
    }

    union.extend_from_slice(&left[left_index..]);
    union.extend_from_slice(&right[right_index..]);
    union
}

#[cfg(test)]
mod tests {
    use super::MatchingRowIndices;
    use super::matching_row_indices_for_rule;
    use crate::domain::DriveLetter;
    use crate::query::QueryRule;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::search_index_bytes::ParsedSearchIndex;
    use crate::search_index::search_index_bytes::SearchIndexBytes;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use uom::si::information::byte;
    use uom::si::usize::Information;

    fn parse_index(rows: &[SearchIndexPathRow]) -> eyre::Result<ParsedSearchIndex<'static>> {
        let bytes = SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(
                DriveLetter::C,
                Information::new::<byte>(123),
                rows.len() as u64,
            ),
            rows,
        )?
        .into_inner()?;
        let bytes = Box::leak(bytes.into_boxed_slice());
        SearchIndexBytes::new(bytes).parse_trusted_for_query()
    }

    fn parse_fixture_index() -> eyre::Result<ParsedSearchIndex<'static>> {
        parse_index(&[
            SearchIndexPathRow {
                path: String::from("C:\\src\\flower.jar").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\pkg\\flowchart.txt").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\pkg\\trees.zip").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ])
    }

    #[test]
    fn contains_rules_return_rows_from_trigram_candidates() -> eyre::Result<()> {
        let parsed = parse_fixture_index()?;
        let rule = "ower".parse::<QueryRule>().expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::RowIndices(vec![0])
        );

        Ok(())
    }

    #[test]
    fn prefix_rules_match_segment_prefixes_in_indexed_queries() -> eyre::Result<()> {
        let parsed = parse_fixture_index()?;
        let rule = "<flo".parse::<QueryRule>().expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::RowIndices(vec![0, 1])
        );

        Ok(())
    }

    #[test]
    fn short_contains_rules_still_match_without_trigrams() -> eyre::Result<()> {
        let parsed = parse_fixture_index()?;
        let rule = "fl".parse::<QueryRule>().expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::RowIndices(vec![0, 1])
        );

        Ok(())
    }

    #[test]
    fn suffix_rules_match_only_terminal_segments_in_indexed_queries() -> eyre::Result<()> {
        let parsed = parse_index(&[
            SearchIndexPathRow {
                path: String::from("C:\\repo\\project.git").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\repo\\.git\\objects\\pack\\pack-a.rev").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\repo\\.git\\refs\\remotes\\origin\\main").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ])?;
        let rule = ".git>".parse::<QueryRule>().expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::RowIndices(vec![0])
        );

        Ok(())
    }

    #[test]
    fn exact_rules_match_only_terminal_segments_in_indexed_queries() -> eyre::Result<()> {
        let parsed = parse_index(&[
            SearchIndexPathRow {
                path: String::from("C:\\repo\\package.json").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\repo\\my-package.json").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\repo\\package.json.backup").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from("C:\\repo\\package.json\\README.md").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ])?;
        let rule = "<package.json>"
            .parse::<QueryRule>()
            .expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::RowIndices(vec![0])
        );

        Ok(())
    }

    #[test]
    fn match_all_rule_returns_match_all_candidates() -> eyre::Result<()> {
        let parsed = parse_fixture_index()?;
        let rule = "<>".parse::<QueryRule>().expect("rule should parse");

        assert_eq!(
            matching_row_indices_for_rule(&parsed, &rule)?,
            MatchingRowIndices::MatchAll { row_count: 3 }
        );

        Ok(())
    }
}
