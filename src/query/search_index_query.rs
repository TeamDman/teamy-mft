use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::query::MatchingRowIndices;
use crate::query::Pathlike;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::matching_row_indices_for_rule;
use crate::query::query_scope::QueryScope;
use crate::search_index::MappedSearchIndex;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use eyre::Context;
use std::ops::ControlFlow;
use std::path::Path;
use teamy_cancellation::CancellationScope;
use tracing::info_span;

fn should_include_indexed_row(
    include_deleted: bool,
    only_deleted: bool,
    has_deleted_entries: bool,
) -> bool {
    if only_deleted {
        return has_deleted_entries;
    }

    include_deleted || !has_deleted_entries
}

fn matching_row_indices_for_scope_component(
    parsed_index: &ParsedSearchIndex<'_>,
    normalized_component: &str,
) -> eyre::Result<MatchingRowIndices> {
    let Some(segment_ids) = parsed_index.segment_ids_for_normalized(normalized_component)? else {
        return Ok(MatchingRowIndices::RowIndices(Vec::new()));
    };
    let mut row_indices = Vec::new();

    for segment_id in segment_ids {
        row_indices.extend(parsed_index.postings(segment_id)?);
    }

    row_indices.sort_unstable();
    row_indices.dedup();

    Ok(MatchingRowIndices::RowIndices(row_indices))
}

fn matching_row_indices_for_scope(
    parsed_index: &ParsedSearchIndex<'_>,
    scope: &QueryScope,
) -> eyre::Result<MatchingRowIndices> {
    let scope_components = scope.normalized_components();
    let mut coarse_scope_components = scope_components.clone();
    coarse_scope_components.sort_unstable();
    coarse_scope_components.dedup();

    if coarse_scope_components.is_empty() {
        let row_count = u32::try_from(parsed_index.row_count())
            .wrap_err("Parsed search index row count does not fit into u32")?;
        return Ok(MatchingRowIndices::MatchAll { row_count });
    }

    let coarse_matches = {
        let _span = info_span!("match_query_scope_components").entered();
        let mut matches: Option<MatchingRowIndices> = None;

        for component in &coarse_scope_components {
            let component_matches =
                matching_row_indices_for_scope_component(parsed_index, component.as_str())?;
            matches = Some(match matches.take() {
                Some(existing) => existing.intersect(component_matches),
                None => component_matches,
            });

            if matches.as_ref().is_some_and(MatchingRowIndices::is_empty) {
                break;
            }
        }

        matches.unwrap_or(MatchingRowIndices::RowIndices(Vec::new()))
    };

    let MatchingRowIndices::RowIndices(row_indices) = coarse_matches else {
        return Ok(coarse_matches);
    };

    info_span!("filter_query_scope_candidates").in_scope(|| {
        let mut exact_matches = Vec::with_capacity(row_indices.len());

        for row_index in row_indices {
            if parsed_index.row_matches_normalized_path_components(
                row_index,
                &scope_components,
                scope.include_descendants,
            )? {
                exact_matches.push(row_index);
            }
        }

        Ok(MatchingRowIndices::RowIndices(exact_matches))
    })
}

fn matching_row_indices_for_scopes(
    parsed_index: &ParsedSearchIndex<'_>,
    scopes: &[QueryScope],
) -> eyre::Result<MatchingRowIndices> {
    let mut matches: Option<MatchingRowIndices> = None;

    for scope in scopes {
        let scope_matches = matching_row_indices_for_scope(parsed_index, scope)?;
        matches = Some(match matches.take() {
            Some(existing) => existing.union(scope_matches),
            None => scope_matches,
        });
    }

    Ok(matches.unwrap_or(MatchingRowIndices::RowIndices(Vec::new())))
}

fn visit_matching_row_indices(
    parsed_index: &ParsedSearchIndex<'_>,
    query_plan: &QueryPlan,
    scopes: &[QueryScope],
    mut visit: impl FnMut(u32) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<ControlFlow<(), ()>> {
    let scope_matches = (!scopes.is_empty())
        .then(|| matching_row_indices_for_scopes(parsed_index, scopes))
        .transpose()?;

    let matched_rows = {
        let _span = info_span!("match_search_index_postings").entered();
        let query_matches = query_plan.query.matching_row_index_candidates(&|rule| {
            #[cfg(feature = "extended_observability")]
            let _span = tracing::debug_span!("match_search_index_rule").entered();
            matching_row_indices_for_rule(parsed_index, rule)
        })?;

        match scope_matches {
            Some(scope_matches) => query_matches.intersect(scope_matches),
            None => query_matches,
        }
    };

    match matched_rows {
        MatchingRowIndices::MatchAll { row_count } => {
            let _span = info_span!("visit_all_matched_row_indices").entered();
            for row_index in 0..row_count {
                let control_flow = {
                    #[cfg(feature = "extended_observability_per_record")]
                    let _span = tracing::debug_span!("visit_all_matched_row_index").entered();
                    visit(row_index)?
                };
                if control_flow == ControlFlow::Break(()) {
                    return Ok(ControlFlow::Break(()));
                }
            }

            Ok(ControlFlow::Continue(()))
        }
        MatchingRowIndices::RowIndices(row_indices) => {
            let _span = info_span!("visit_matched_row_indices").entered();
            for row_index in row_indices {
                if visit(row_index)? == ControlFlow::Break(()) {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        }
    }
}

fn visit_parsed_search_index_rows(
    parsed_index: &ParsedSearchIndex<'_>,
    query_plan: &QueryPlan,
    scopes: &[QueryScope],
    include_deleted: bool,
    only_deleted: bool,
    mut visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<(usize, ControlFlow<(), ()>)> {
    let loaded_rows = parsed_index.row_count();
    let _span = info_span!("materialize_matched_index_rows").entered();
    let control_flow = {
        let _span = info_span!("visit_matched_index_rows").entered();
        visit_matching_row_indices(parsed_index, query_plan, scopes, |row_index| {
            let (path, has_deleted_entries, frn, size_bytes, modified_unix_ms) = {
                #[cfg(feature = "extended_observability_per_record")]
                let _span = tracing::debug_span!("read_matched_index_row").entered();
                let row = parsed_index.row_view(row_index as usize)?;
                (
                    row.path(),
                    row.has_deleted_entries,
                    row.frn,
                    row.size_bytes,
                    row.modified_unix_ms,
                )
            };

            let should_include = {
                #[cfg(feature = "extended_observability_per_record")]
                let _span = tracing::debug_span!("evaluate_deleted_row_filter").entered();
                should_include_indexed_row(include_deleted, only_deleted, has_deleted_entries)
            };

            if !should_include {
                return Ok(ControlFlow::Continue(()));
            }
            {
                #[cfg(feature = "extended_observability_per_record")]
                let _span = tracing::debug_span!("emit_matched_index_row").entered();
                visit(QueryResultRow {
                    path,
                    has_deleted_entries,
                    is_filtered: false,
                    frn,
                    size_bytes,
                    modified_unix_ms,
                })
            }
        })
    }?;

    if control_flow == ControlFlow::Break(()) {
        return Ok((loaded_rows, ControlFlow::Break(())));
    }

    Ok((loaded_rows, ControlFlow::Continue(())))
}

fn collect_matching_row_refs(
    parsed_index: &ParsedSearchIndex<'_>,
    query_plan: &QueryPlan,
    scopes: &[QueryScope],
    cancel: Option<&CancellationScope>,
) -> eyre::Result<(Vec<MatchingRowRef>, ControlFlow<(), ()>)> {
    let _span = info_span!("collect_matching_row_refs").entered();
    let mut rows = Vec::new();
    let control_flow = visit_matching_row_indices(parsed_index, query_plan, scopes, |row_index| {
        if cancel.is_some_and(CancellationScope::is_cancelled) {
            return Ok(ControlFlow::Break(()));
        }
        let path = parsed_index.row_view(row_index as usize)?.path();
        rows.push(MatchingRowRef { row_index, path });
        Ok(ControlFlow::Continue(()))
    })?;
    Ok((rows, control_flow))
}

fn materialize_row(
    parsed_index: &ParsedSearchIndex<'_>,
    row_index: u32,
) -> eyre::Result<QueryResultRow> {
    let row = parsed_index.row_view(row_index as usize)?;
    Ok(QueryResultRow {
        path: row.path(),
        has_deleted_entries: row.has_deleted_entries,
        is_filtered: false,
        frn: row.frn,
        size_bytes: row.size_bytes,
        modified_unix_ms: row.modified_unix_ms,
    })
}

pub(crate) fn visit_merged_parsed_search_index_rows(
    base: &ParsedSearchIndex<'_>,
    overlay: Option<&ParsedSearchIndex<'_>>,
    query_plan: &QueryPlan,
    scopes: &[QueryScope],
    cancel: Option<&CancellationScope>,
    mut visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<(usize, ControlFlow<(), ()>)> {
    let loaded_rows = base.row_count() + overlay.map_or(0, ParsedSearchIndex::row_count);
    if cancel.is_some_and(CancellationScope::is_cancelled) {
        return Ok((loaded_rows, ControlFlow::Break(())));
    }
    let Some(overlay) = overlay.filter(|overlay| overlay.row_count() != 0) else {
        return visit_parsed_search_index_rows(
            base,
            query_plan,
            scopes,
            query_plan.include_deleted,
            query_plan.only_deleted,
            |row| {
                if cancel.is_some_and(CancellationScope::is_cancelled) {
                    return Ok(ControlFlow::Break(()));
                }
                visit(row)
            },
        );
    };

    // Both states must participate in the merge: a deleted row suppresses a live
    // base row, and a live replacement suppresses a deleted base row.
    let (mut base_rows, control_flow) =
        collect_matching_row_refs(base, query_plan, scopes, cancel)?;
    if control_flow == ControlFlow::Break(()) {
        return Ok((loaded_rows, control_flow));
    }
    let (mut overlay_rows, control_flow) =
        collect_matching_row_refs(overlay, query_plan, scopes, cancel)?;
    if control_flow == ControlFlow::Break(()) {
        return Ok((loaded_rows, control_flow));
    }
    base_rows.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    overlay_rows.sort_unstable_by(|left, right| left.path.cmp(&right.path));

    let mut base_offset = 0_usize;
    let mut overlay_offset = 0_usize;
    while base_offset < base_rows.len() || overlay_offset < overlay_rows.len() {
        if cancel.is_some_and(CancellationScope::is_cancelled) {
            return Ok((loaded_rows, ControlFlow::Break(())));
        }
        let row = match (base_rows.get(base_offset), overlay_rows.get(overlay_offset)) {
            (Some(base_row), Some(overlay_row)) => {
                if overlay_row.path <= base_row.path {
                    if overlay_row.path == base_row.path {
                        base_offset += 1;
                    }
                    overlay_offset += 1;
                    materialize_row(overlay, overlay_row.row_index)?
                } else {
                    base_offset += 1;
                    materialize_row(base, base_row.row_index)?
                }
            }
            (Some(base_row), None) => {
                base_offset += 1;
                materialize_row(base, base_row.row_index)?
            }
            (None, Some(overlay_row)) => {
                overlay_offset += 1;
                materialize_row(overlay, overlay_row.row_index)?
            }
            (None, None) => break,
        };
        if !should_include_indexed_row(
            query_plan.include_deleted,
            query_plan.only_deleted,
            row.has_deleted_entries,
        ) {
            continue;
        }
        if visit(row)? == ControlFlow::Break(()) {
            return Ok((loaded_rows, ControlFlow::Break(())));
        }
    }
    Ok((loaded_rows, ControlFlow::Continue(())))
}

pub(crate) fn visit_drive_search_index_rows(
    drive_letter: DriveLetter,
    sync_dir: &Path,
    query_plan: &QueryPlan,
    scopes: &[QueryScope],
    include_deleted: bool,
    only_deleted: bool,
    visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
) -> eyre::Result<usize> {
    let paths = DriveArtifactInfo::new(sync_dir, drive_letter);
    paths.require_base_search_index()?;
    let base = MappedSearchIndex::open(&paths.base_index_path).wrap_err_with(|| {
        format!(
            "Failed loading base search index for drive {} from {}",
            drive_letter,
            paths.base_index_path.display()
        )
    })?;
    let overlay = base.matching_overlay(&paths)?;
    let base_parsed = SearchIndexBytes::new(base.bytes())
        .parse_trusted_for_query()
        .wrap_err_with(|| {
            format!(
                "Failed preparing search index rows from {}",
                paths.base_index_path.display()
            )
        })?;
    let overlay_parsed = overlay
        .as_ref()
        .map(|mapped| SearchIndexBytes::new(mapped.bytes()).parse_trusted_for_query())
        .transpose()
        .wrap_err_with(|| {
            format!(
                "Failed preparing search index rows from {}",
                paths.overlay_index_path.display()
            )
        })?;
    let adjusted_plan;
    let query_plan = if (query_plan.include_deleted, query_plan.only_deleted)
        == (include_deleted, only_deleted)
    {
        query_plan
    } else {
        adjusted_plan = QueryPlan {
            include_deleted,
            only_deleted,
            ..query_plan.clone()
        };
        &adjusted_plan
    };
    let (loaded_rows, _) = visit_merged_parsed_search_index_rows(
        &base_parsed,
        overlay_parsed.as_ref(),
        query_plan,
        scopes,
        None,
        visit,
    )
    .wrap_err_with(|| {
        format!("Failed visiting matched search index rows for drive {drive_letter}")
    })?;
    Ok(loaded_rows)
}

struct MatchingRowRef {
    row_index: u32,
    path: Pathlike,
}

#[cfg(test)]
mod tests;
