use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupMode;
use crate::query::BatchLookupRequest;
use crate::query::QueryScope;
use crate::search_index::MappedSearchIndex;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::bracketed_tokens::strip_outer_brackets;
use crate::search_index::search_index_bytes::bracketed_tokens::terminal_matches_bracketed_token;
use aho_corasick::AhoCorasick;
use eyre::Context;
use rayon::prelude::*;
use rustc_hash::FxBuildHasher;
use rustc_hash::FxHashMap;
use std::ops::ControlFlow;
use std::path::Path;
use teamy_cancellation::CancellationScope;
use tracing::info_span;

fn should_include_batch_row(
    include_deleted: bool,
    only_deleted: bool,
    has_deleted_entries: bool,
) -> bool {
    if only_deleted {
        return has_deleted_entries;
    }
    include_deleted || !has_deleted_entries
}

fn normalize_extensions(extensions: &[String]) -> Vec<String> {
    let mut normalized = extensions
        .iter()
        .filter_map(|ext| {
            let trimmed = ext.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with('.') {
                Some(lower)
            } else {
                Some(format!(".{lower}"))
            }
        })
        .collect::<Vec<_>>();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
}

fn terminal_matches_extensions(
    normalized_terminal: &str,
    normalized_extensions: &[String],
) -> bool {
    if normalized_extensions.is_empty() {
        return true;
    }
    let Some(dot) = normalized_terminal.rfind('.') else {
        return false;
    };
    let suffix = &normalized_terminal[dot..];
    normalized_extensions
        .binary_search_by(|ext| ext.as_str().cmp(suffix))
        .is_ok()
}

fn row_matches_scopes(
    parsed: &ParsedSearchIndex<'_>,
    row_index: u32,
    scopes: &[(Vec<String>, bool)],
) -> eyre::Result<bool> {
    if scopes.is_empty() {
        return Ok(true);
    }
    for (components, include_descendants) in scopes {
        if parsed.row_matches_normalized_path_components(
            row_index,
            components,
            *include_descendants,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_bracketed_token_hits(
    parsed: &ParsedSearchIndex<'_>,
    request: &BatchLookupRequest,
    normalized_extensions: &[String],
    scopes: &[(Vec<String>, bool)],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let _span = info_span!(
        "batch_lookup_bracketed_tokens",
        needles = request.needles.len()
    )
    .entered();
    let mut hits = Vec::new();
    for (idx, raw_needle) in request.needles.iter().enumerate() {
        if idx.is_multiple_of(1024) && cancel.is_some_and(CancellationScope::is_cancelled) {
            break;
        }
        let stripped = strip_outer_brackets(raw_needle.trim());
        if stripped.is_empty() {
            continue;
        }
        let normalized = stripped.to_lowercase();
        let Some(postings) = parsed.bracketed_token_postings(&normalized)? else {
            continue;
        };
        let needle_index = u32::try_from(idx)
            .wrap_err_with(|| format!("Batch needle index {idx} does not fit into u32"))?;
        for row_index in postings {
            let terminal = parsed.row_terminal_segment(row_index)?;
            if !terminal_matches_extensions(terminal.normalized, normalized_extensions) {
                continue;
            }
            if request.case_sensitive
                && !terminal_matches_bracketed_token(&terminal.display_lossy(), stripped, true)
            {
                continue;
            }
            if !row_matches_scopes(parsed, row_index, scopes)? {
                continue;
            }
            hits.push((needle_index, row_index));
        }
    }
    Ok(hits)
}

fn collect_exact_segment_hits(
    parsed: &ParsedSearchIndex<'_>,
    request: &BatchLookupRequest,
    normalized_extensions: &[String],
    scopes: &[(Vec<String>, bool)],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let _span = info_span!(
        "batch_lookup_exact_segments",
        needles = request.needles.len()
    )
    .entered();
    let mut hits = Vec::new();
    for (idx, raw_needle) in request.needles.iter().enumerate() {
        if idx.is_multiple_of(1024) && cancel.is_some_and(CancellationScope::is_cancelled) {
            break;
        }
        if raw_needle.is_empty() {
            continue;
        }
        let normalized = raw_needle.to_lowercase();
        let Some(segment_ids) = parsed.segment_ids_for_normalized(&normalized)? else {
            continue;
        };
        let needle_index = u32::try_from(idx)
            .wrap_err_with(|| format!("Batch needle index {idx} does not fit into u32"))?;
        let mut row_ids = Vec::new();
        for segment_id in segment_ids {
            if request.case_sensitive
                && parsed.segment(segment_id)?.display_bytes() != raw_needle.as_bytes()
            {
                continue;
            }
            row_ids.extend(parsed.postings(segment_id)?);
        }
        row_ids.sort_unstable();
        row_ids.dedup();
        for row_index in row_ids {
            if !normalized_extensions.is_empty() {
                let terminal = parsed.row_terminal_segment(row_index)?;
                if !terminal_matches_extensions(terminal.normalized, normalized_extensions) {
                    continue;
                }
            }
            if !row_matches_scopes(parsed, row_index, scopes)? {
                continue;
            }
            hits.push((needle_index, row_index));
        }
    }
    Ok(hits)
}

fn collect_substring_hits(
    parsed: &ParsedSearchIndex<'_>,
    request: &BatchLookupRequest,
    normalized_extensions: &[String],
    scopes: &[(Vec<String>, bool)],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let _span = info_span!("batch_lookup_substrings", needles = request.needles.len()).entered();
    let mut pattern_needle_indices = Vec::new();
    let mut lower_patterns = Vec::new();
    let mut raw_patterns: Vec<&str> = Vec::new();
    for (idx, raw_needle) in request.needles.iter().enumerate() {
        if raw_needle.is_empty() {
            continue;
        }
        let needle_index = u32::try_from(idx)
            .wrap_err_with(|| format!("Batch needle index {idx} does not fit into u32"))?;
        pattern_needle_indices.push(needle_index);
        lower_patterns.push(raw_needle.to_lowercase());
        raw_patterns.push(raw_needle.as_str());
    }
    if lower_patterns.is_empty() {
        return Ok(Vec::new());
    }

    let automaton = AhoCorasick::new(&lower_patterns)
        .wrap_err("Failed compiling multi-needle Aho-Corasick automaton")?;
    let segment_count = parsed.segment_count();
    let case_sensitive = request.case_sensitive;

    let segment_matches = (0..segment_count)
        .into_par_iter()
        .filter_map(|segment_index| {
            if cancel.is_some_and(CancellationScope::is_cancelled) {
                return None;
            }
            let segment_id = u32::try_from(segment_index).ok()?;
            let segment = parsed.segment(segment_id).ok()?;
            let mut matched_needles = Vec::new();
            let display_str = case_sensitive.then(|| segment.display_lossy());
            for mat in automaton.find_overlapping_iter(segment.normalized) {
                let pat_idx = mat.pattern().as_usize();
                if let Some(display) = display_str.as_deref()
                    && !display.contains(raw_patterns[pat_idx])
                {
                    continue;
                }
                matched_needles.push(pattern_needle_indices[pat_idx]);
            }
            if matched_needles.is_empty() {
                return None;
            }
            matched_needles.sort_unstable();
            matched_needles.dedup();
            Some((segment_id, matched_needles))
        })
        .collect::<Vec<_>>();

    if cancel.is_some_and(CancellationScope::is_cancelled) {
        return Ok(Vec::new());
    }

    let mut hits = Vec::new();
    for (segment_id, matched_needles) in segment_matches {
        for row_index in parsed.postings(segment_id)? {
            if !normalized_extensions.is_empty() {
                let terminal = parsed.row_terminal_segment(row_index)?;
                if !terminal_matches_extensions(terminal.normalized, normalized_extensions) {
                    continue;
                }
            }
            if !row_matches_scopes(parsed, row_index, scopes)? {
                continue;
            }
            for &needle_index in &matched_needles {
                hits.push((needle_index, row_index));
            }
        }
    }
    hits.sort_unstable();
    hits.dedup();
    Ok(hits)
}

fn collect_frn_hits(
    parsed: &ParsedSearchIndex<'_>,
    request: &BatchLookupRequest,
    normalized_extensions: &[String],
    scopes: &[(Vec<String>, bool)],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let _span = info_span!("batch_lookup_frns", needles = request.needles.len()).entered();
    let mut hits = Vec::new();
    for (idx, raw_needle) in request.needles.iter().enumerate() {
        if idx.is_multiple_of(1024) && cancel.is_some_and(CancellationScope::is_cancelled) {
            break;
        }
        let trimmed = raw_needle.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frn = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u64::from_str_radix(hex, 16)
        } else {
            trimmed.parse::<u64>()
        }
        .wrap_err_with(|| format!("Invalid FRN needle {trimmed:?} at index {idx}"))?;
        let needle_index = u32::try_from(idx)
            .wrap_err_with(|| format!("Batch needle index {idx} does not fit into u32"))?;
        for row_index in parsed.row_indices_for_frn(frn) {
            if !normalized_extensions.is_empty() {
                let terminal = parsed.row_terminal_segment(row_index)?;
                if !terminal_matches_extensions(terminal.normalized, normalized_extensions) {
                    continue;
                }
            }
            if !row_matches_scopes(parsed, row_index, scopes)? {
                continue;
            }
            hits.push((needle_index, row_index));
        }
    }
    Ok(hits)
}

fn collect_index_batch_hits(
    parsed: &ParsedSearchIndex<'_>,
    request: &BatchLookupRequest,
    normalized_extensions: &[String],
    scopes: &[(Vec<String>, bool)],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<Vec<(u32, u32)>> {
    match request.mode {
        BatchLookupMode::BracketedToken => {
            collect_bracketed_token_hits(parsed, request, normalized_extensions, scopes, cancel)
        }
        BatchLookupMode::ExactSegment => {
            collect_exact_segment_hits(parsed, request, normalized_extensions, scopes, cancel)
        }
        BatchLookupMode::Substring => {
            collect_substring_hits(parsed, request, normalized_extensions, scopes, cancel)
        }
        BatchLookupMode::Frn => {
            collect_frn_hits(parsed, request, normalized_extensions, scopes, cancel)
        }
    }
}

/// Evaluate a multi-needle [`BatchLookupRequest`] against a base index and optional USN overlay.
///
/// Overlay rows override matching `(needle_index, path)` entries from the base index so deleted
/// live paths are suppressed and newly created or moved paths are emitted accurately.
///
/// # Errors
///
/// Returns an error if reading index tables, compiling the substring automaton, or invoking
/// `visit` fails.
#[expect(
    clippy::too_many_lines,
    reason = "merged base and overlay batch evaluation keeps override suppression and FRN exact-path checks visible in one pass"
)]
pub(crate) fn visit_merged_batch_lookup_hits(
    base: &ParsedSearchIndex<'_>,
    overlay: Option<&ParsedSearchIndex<'_>>,
    request: &BatchLookupRequest,
    scopes: &[QueryScope],
    cancel: Option<&CancellationScope>,
    mut visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<ControlFlow<(), ()>> {
    if request.needles.is_empty() || cancel.is_some_and(CancellationScope::is_cancelled) {
        return Ok(ControlFlow::Continue(()));
    }
    let normalized_extensions = normalize_extensions(&request.extensions);
    let scope_components = scopes
        .iter()
        .map(|scope| (scope.normalized_components(), scope.include_descendants))
        .collect::<Vec<_>>();
    let overlay = overlay.filter(|overlay| overlay.row_count() != 0);

    let base_hits = collect_index_batch_hits(
        base,
        request,
        &normalized_extensions,
        &scope_components,
        cancel,
    )?;
    if cancel.is_some_and(CancellationScope::is_cancelled) {
        return Ok(ControlFlow::Break(()));
    }

    let Some(overlay) = overlay else {
        for (needle_index, row_index) in base_hits {
            if cancel.is_some_and(CancellationScope::is_cancelled) {
                return Ok(ControlFlow::Break(()));
            }
            let has_deleted_entries = base.row_has_deleted_entries(row_index)?;
            if !should_include_batch_row(
                request.include_deleted,
                request.only_deleted,
                has_deleted_entries,
            ) {
                continue;
            }
            let view = base.row_view(row_index as usize)?;
            if visit(BatchLookupHit {
                needle_index,
                path: view.path(),
                has_deleted_entries: view.has_deleted_entries,
                frn: view.frn,
                size_bytes: view.size_bytes,
                modified_unix_ms: view.modified_unix_ms,
            })? == ControlFlow::Break(())
            {
                return Ok(ControlFlow::Break(()));
            }
        }
        return Ok(ControlFlow::Continue(()));
    };

    let overlay_hits = collect_index_batch_hits(
        overlay,
        request,
        &normalized_extensions,
        &scope_components,
        cancel,
    )?;
    if cancel.is_some_and(CancellationScope::is_cancelled) {
        return Ok(ControlFlow::Break(()));
    }

    let mut merged =
        FxHashMap::with_capacity_and_hasher(base_hits.len() + overlay_hits.len(), FxBuildHasher);
    for (needle_index, row_index) in base_hits {
        let view = base.row_view(row_index as usize)?;
        let path = view.path();
        if request.mode == BatchLookupMode::Frn && overlay.find_exact_path_row(&path)?.is_some() {
            // An overlay row at the same path supersedes the base row even if another FRN now owns it.
            continue;
        }
        merged.insert(
            (needle_index, path),
            (
                view.has_deleted_entries,
                view.frn,
                view.size_bytes,
                view.modified_unix_ms,
            ),
        );
    }
    for (needle_index, row_index) in overlay_hits {
        let view = overlay.row_view(row_index as usize)?;
        merged.insert(
            (needle_index, view.path()),
            (
                view.has_deleted_entries,
                view.frn,
                view.size_bytes,
                view.modified_unix_ms,
            ),
        );
    }

    let mut ordered = merged
        .into_iter()
        .filter(|&(_, (has_deleted_entries, _, _, _))| {
            should_include_batch_row(
                request.include_deleted,
                request.only_deleted,
                has_deleted_entries,
            )
        })
        .map(
            |((needle_index, path), (has_deleted_entries, frn, size_bytes, modified_unix_ms))| {
                BatchLookupHit {
                    needle_index,
                    path,
                    has_deleted_entries,
                    frn,
                    size_bytes,
                    modified_unix_ms,
                }
            },
        )
        .collect::<Vec<_>>();
    ordered.sort_unstable_by(|left, right| {
        left.needle_index
            .cmp(&right.needle_index)
            .then_with(|| left.path.cmp(&right.path))
    });

    for hit in ordered {
        if cancel.is_some_and(CancellationScope::is_cancelled) {
            return Ok(ControlFlow::Break(()));
        }
        if visit(hit)? == ControlFlow::Break(()) {
            return Ok(ControlFlow::Break(()));
        }
    }
    Ok(ControlFlow::Continue(()))
}

pub(crate) fn visit_drive_batch_lookup_hits(
    drive_letter: DriveLetter,
    sync_dir: &Path,
    request: &BatchLookupRequest,
    scopes: &[QueryScope],
    cancel: Option<&CancellationScope>,
    visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<ControlFlow<(), ()>> {
    let paths = DriveArtifactInfo::new(sync_dir, drive_letter);
    paths.require_base_search_index()?;
    let base = MappedSearchIndex::open(&paths.base_index_path).wrap_err_with(|| {
        format!(
            "Failed loading base search index for drive {drive_letter} from {}",
            paths.base_index_path.display()
        )
    })?;
    let overlay = base.matching_overlay(&paths)?;
    let base_parsed = SearchIndexBytes::new(base.bytes()).parse_trusted_for_query()?;
    let overlay_parsed = overlay
        .as_ref()
        .map(|mapped| SearchIndexBytes::new(mapped.bytes()).parse_trusted_for_query())
        .transpose()?;
    visit_merged_batch_lookup_hits(
        &base_parsed,
        overlay_parsed.as_ref(),
        request,
        scopes,
        cancel,
        visit,
    )
}

#[cfg(test)]
mod tests {
    use super::visit_merged_batch_lookup_hits;
    use crate::domain::DriveLetter;
    use crate::query::BatchLookupHit;
    use crate::query::BatchLookupMode;
    use crate::query::BatchLookupRequest;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::search_index_bytes::ParsedSearchIndex;
    use crate::search_index::search_index_bytes::SearchIndexBytes;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use std::io::Write;
    use std::ops::ControlFlow;
    use std::time::Instant;
    use uom::si::information::byte;
    use uom::si::usize::Information;

    fn build_index(rows: &[SearchIndexPathRow]) -> eyre::Result<Vec<u8>> {
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(
                DriveLetter::C,
                Information::new::<byte>(1024),
                u64::try_from(rows.len())?,
            ),
            rows,
        )?
        .into_inner()
    }

    fn collect_hits(
        base: &ParsedSearchIndex<'_>,
        overlay: Option<&ParsedSearchIndex<'_>>,
        request: &BatchLookupRequest,
    ) -> eyre::Result<Vec<BatchLookupHit>> {
        let mut hits = Vec::new();
        let _ = visit_merged_batch_lookup_hits(base, overlay, request, &[], None, |hit| {
            hits.push(hit);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(hits)
    }

    #[test]
    fn bracketed_token_batch_matches_prefixed_legacy_case_and_overlay() -> eyre::Result<()> {
        let base_bytes = build_index(&[
            SearchIndexPathRow {
                path: String::from(r"I:\YouTube\Video [yt_dQw4w9WgXcQ].mkv").into(),
                has_deleted_entries: false,
                frn: Some(101),
                modified_unix_ms: Some(1_700_000_000_000),
                size_bytes: Some(10_000),
            },
            SearchIndexPathRow {
                path: String::from(r"I:\YouTube\Video [yt_dQw4w9WgXcQ].en.vtt").into(),
                has_deleted_entries: false,
                frn: Some(102),
                modified_unix_ms: Some(1_700_000_000_100),
                size_bytes: Some(200),
            },
            SearchIndexPathRow {
                path: String::from(r"D:\Old\Legacy [abc123DEF45].mp4").into(),
                has_deleted_entries: false,
                frn: Some(103),
                modified_unix_ms: Some(1_700_000_000_200),
                size_bytes: Some(5_000),
            },
            SearchIndexPathRow {
                path: String::from(r"D:\Old\WrongCase [abc123def45].mp4").into(),
                has_deleted_entries: false,
                frn: Some(104),
                modified_unix_ms: Some(1_700_000_000_300),
                size_bytes: Some(6_000),
            },
            SearchIndexPathRow {
                path: String::from(r"G:\X\Post [x_1893204912345678901].mp4").into(),
                has_deleted_entries: false,
                frn: Some(105),
                modified_unix_ms: Some(1_700_000_000_400),
                size_bytes: Some(7_000),
            },
        ])?;
        let overlay_bytes = build_index(&[
            // Legacy file was deleted, and a new Instagram file appeared live.
            SearchIndexPathRow {
                path: String::from(r"D:\Old\Legacy [abc123DEF45].mp4").into(),
                has_deleted_entries: true,
                frn: Some(103),
                modified_unix_ms: Some(1_700_000_000_200),
                size_bytes: Some(5_000),
            },
            SearchIndexPathRow {
                path: String::from(r"G:\IG\Reel [ig_C8xYz_12345].mp4").into(),
                has_deleted_entries: false,
                frn: Some(106),
                modified_unix_ms: Some(1_700_000_000_500),
                size_bytes: Some(8_000),
            },
        ])?;

        let base = SearchIndexBytes::new(&base_bytes).parse()?;
        let overlay = SearchIndexBytes::new(&overlay_bytes).parse()?;

        let request = BatchLookupRequest {
            needles: vec![
                String::from("dQw4w9WgXcQ"),
                String::from("abc123DEF45"),
                String::from("x_1893204912345678901"),
                String::from("C8xYz_12345"),
                String::from("missing_id"),
            ],
            mode: BatchLookupMode::BracketedToken,
            case_sensitive: true,
            extensions: vec![String::from(".mkv"), String::from(".mp4")],
            ..BatchLookupRequest::default()
        };

        let hits = collect_hits(&base, Some(&overlay), &request)?;
        assert_eq!(
            hits,
            vec![
                BatchLookupHit {
                    needle_index: 0,
                    path: String::from(r"I:\YouTube\Video [yt_dQw4w9WgXcQ].mkv").into(),
                    has_deleted_entries: false,
                    frn: Some(101),
                    size_bytes: Some(10_000),
                    modified_unix_ms: Some(1_700_000_000_000),
                },
                BatchLookupHit {
                    needle_index: 2,
                    path: String::from(r"G:\X\Post [x_1893204912345678901].mp4").into(),
                    has_deleted_entries: false,
                    frn: Some(105),
                    size_bytes: Some(7_000),
                    modified_unix_ms: Some(1_700_000_000_400),
                },
                BatchLookupHit {
                    needle_index: 3,
                    path: String::from(r"G:\IG\Reel [ig_C8xYz_12345].mp4").into(),
                    has_deleted_entries: false,
                    frn: Some(106),
                    size_bytes: Some(8_000),
                    modified_unix_ms: Some(1_700_000_000_500),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn exact_segment_and_substring_batch_modes_respect_case_sensitivity() -> eyre::Result<()> {
        let base_bytes = build_index(&[
            SearchIndexPathRow {
                path: String::from(r"G:\State\events\yt\dQ\dQw4w9WgXcQ\meta.json").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from(r"G:\Legacy\unbracketed_dQw4w9WgXcQ_clip.webm").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from(r"G:\Legacy\unbracketed_dqw4w9wgxcq_wrong.webm").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        ])?;
        let base = SearchIndexBytes::new(&base_bytes).parse()?;

        let exact_hits = collect_hits(
            &base,
            None,
            &BatchLookupRequest {
                needles: vec![String::from("dQw4w9WgXcQ"), String::from("dqw4w9wgxcq")],
                mode: BatchLookupMode::ExactSegment,
                case_sensitive: true,
                ..BatchLookupRequest::default()
            },
        )?;
        assert_eq!(exact_hits.len(), 1);
        assert_eq!(exact_hits[0].needle_index, 0);

        let sub_hits = collect_hits(
            &base,
            None,
            &BatchLookupRequest {
                needles: vec![String::from("dQw4w9WgXcQ"), String::from("dqw4w9wgxcq")],
                mode: BatchLookupMode::Substring,
                case_sensitive: true,
                extensions: vec![String::from("webm")],
                ..BatchLookupRequest::default()
            },
        )?;
        assert_eq!(sub_hits.len(), 2);
        assert_eq!(sub_hits[0].needle_index, 0);
        assert_eq!(
            sub_hits[0].path.as_str(),
            r"G:\Legacy\unbracketed_dQw4w9WgXcQ_clip.webm"
        );
        assert_eq!(sub_hits[1].needle_index, 1);
        assert_eq!(
            sub_hits[1].path.as_str(),
            r"G:\Legacy\unbracketed_dqw4w9wgxcq_wrong.webm"
        );
        Ok(())
    }

    #[test]
    #[ignore = "1M-row / 100k-needle release benchmark (run with cargo test --release -- --ignored --nocapture bench_100k_batch_lookup)"]
    fn bench_100k_batch_lookup() -> eyre::Result<()> {
        let mut rows = Vec::with_capacity(1_000_000);
        for index in 0_u32..950_000 {
            rows.push(SearchIndexPathRow {
                path: format!(r"C:\Files\dir_{}\file_{index}.txt", index % 500).into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            });
        }
        for index in 0_u32..50_000 {
            rows.push(SearchIndexPathRow {
                path: format!(
                    r"I:\YouTube\Channel_{}\Title {index} [yt_vid{index:08}].mkv",
                    index % 200
                )
                .into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            });
        }
        let build_started = Instant::now();
        let bytes = build_index(&rows)?;
        let build_elapsed = build_started.elapsed();

        let parse_started = Instant::now();
        let layout = SearchIndexBytes::new(&bytes).parse_trusted_layout()?;
        let parse_elapsed = parse_started.elapsed();

        let needles = (0_u32..100_000)
            .map(|index| format!("vid{index:08}"))
            .collect::<Vec<_>>();
        let request = BatchLookupRequest {
            needles,
            mode: BatchLookupMode::BracketedToken,
            case_sensitive: true,
            ..BatchLookupRequest::default()
        };

        let query_started = Instant::now();
        let parsed = ParsedSearchIndex::from_cached_layout(&bytes, layout)?;
        let hits = collect_hits(&parsed, None, &request)?;
        let query_elapsed = query_started.elapsed();

        assert_eq!(hits.len(), 50_000);
        writeln!(
            std::io::stdout().lock(),
            "bench_100k_batch_lookup: rows={} needles={} hits={} index_bytes={} build_ms={} parse_ms={} query_ms={}",
            rows.len(),
            request.needles.len(),
            hits.len(),
            bytes.len(),
            build_elapsed.as_millis(),
            parse_elapsed.as_millis(),
            query_elapsed.as_millis(),
        )?;
        Ok(())
    }
}
