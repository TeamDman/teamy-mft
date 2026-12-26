use super::query_runtime::BatchLookupHitVisitor;
use super::query_runtime::QueryRowVisitor;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::machine::MachineConfig;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupMode;
use crate::query::BatchLookupRequest;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QueryRowFilter;
use crate::query::QueryRuntime;
use crate::query::QueryScope;
use crate::query::resolve_query_scopes;
use crate::query::search_index_query::visit_merged_parsed_search_index_rows;
use crate::query::visit_merged_batch_lookup_hits;
use crate::search_index::MappedSearchIndex;
use crate::search_index::search_index_bytes::CachedSearchIndexLayout;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::windows_utils::storage::DriveLetterPattern;
use eyre::Context;
use eyre::ContextCompat;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use teamy_cancellation::CancellationScope;
use tracing::info_span;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum QuerySessionBackend {
    Local,
    DaemonRpc,
}

/// A persistent in-process query facade.
///
/// Use `QuerySession` when a caller intends to issue multiple queries against
/// the same published index cache in one process and wants to reuse cached
/// drive state across those requests. For one-shot backend-agnostic query
/// execution, prefer `QueryRuntime`.
#[derive(Debug)]
pub struct QuerySession {
    backend: QuerySessionBackend,
    sync_dir: PathBuf,
    published_index_cache: HashMap<DriveLetter, CachedPublishedDriveQuery>,
}

#[derive(Debug)]
struct CachedPublishedDriveQuery {
    drive: DriveLetter,
    base_index: MappedSearchIndex,
    base_layout: CachedSearchIndexLayout,
    overlay_index: Option<(MappedSearchIndex, CachedSearchIndexLayout)>,
}

impl QuerySession {
    /// # Errors
    ///
    /// Returns an error if the local sync directory cannot be loaded from
    /// config.
    pub fn local() -> eyre::Result<Self> {
        Ok(Self {
            backend: QuerySessionBackend::Local,
            sync_dir: MachineConfig::load()?.sync_dir.into_inner(),
            published_index_cache: HashMap::new(),
        })
    }

    /// Create a local session targeting a specific published-index directory.
    #[must_use]
    pub fn local_in_sync_dir(sync_dir: PathBuf) -> Self {
        Self {
            backend: QuerySessionBackend::Local,
            sync_dir,
            published_index_cache: HashMap::new(),
        }
    }

    /// # Errors
    ///
    /// Returns an error if the local sync directory cannot be loaded from
    /// config.
    pub fn daemon_rpc() -> eyre::Result<Self> {
        Ok(Self {
            backend: QuerySessionBackend::DaemonRpc,
            sync_dir: MachineConfig::load()?.sync_dir.into_inner(),
            published_index_cache: HashMap::new(),
        })
    }

    /// # Errors
    ///
    /// Returns an error if the configured backend cannot answer the query.
    pub fn visit_rows(
        &mut self,
        query_plan: QueryPlan,
        cancel: &CancellationScope,
        visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<()> {
        let mut visit = visit;
        self.visit_rows_dyn(query_plan, cancel, &mut visit)
    }

    pub(crate) fn visit_rows_dyn(
        &mut self,
        query_plan: QueryPlan,
        cancel: &CancellationScope,
        visit: &mut QueryRowVisitor<'_>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_rows_dyn").entered();
        if cancel.is_cancelled() {
            return Ok(());
        }

        let limit = query_plan.limit.get();
        let mut visited_rows = 0_usize;
        let mut visit_with_limit = |row| {
            visited_rows += 1;
            match visit(row)? {
                ControlFlow::Continue(()) => {
                    if let Some(limit) = limit
                        && visited_rows >= limit
                    {
                        return Ok(ControlFlow::Break(()));
                    }
                    Ok(ControlFlow::Continue(()))
                }
                ControlFlow::Break(()) => Ok(ControlFlow::Break(())),
            }
        };

        match self.backend {
            QuerySessionBackend::Local => {
                self.visit_published_index_rows(&query_plan, cancel, &mut visit_with_limit)?;
            }
            QuerySessionBackend::DaemonRpc => {
                QueryRuntime::daemon_rpc().visit_rows_dyn(
                    query_plan,
                    cancel,
                    &mut visit_with_limit,
                )?;
            }
        }

        Ok(())
    }

    /// Resolve a multi-needle [`BatchLookupRequest`] using this session's backend and cached
    /// per-drive index layouts.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured backend cannot answer the batch lookup.
    pub fn visit_batch_hits(
        &mut self,
        request: BatchLookupRequest,
        cancel: &CancellationScope,
        visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<()> {
        let mut visit = visit;
        self.visit_batch_hits_dyn(request, cancel, &mut visit)
    }

    pub(crate) fn visit_batch_hits_dyn(
        &mut self,
        request: BatchLookupRequest,
        cancel: &CancellationScope,
        visit: &mut BatchLookupHitVisitor<'_>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_batch_hits_dyn", needles = request.needles.len()).entered();
        if cancel.is_cancelled() || request.needles.is_empty() {
            return Ok(());
        }

        match self.backend {
            QuerySessionBackend::Local => {
                self.visit_published_index_batch_hits(&request, cancel, visit)?;
            }
            QuerySessionBackend::DaemonRpc => {
                QueryRuntime::daemon_rpc().visit_batch_hits_dyn(request, cancel, visit)?;
            }
        }

        Ok(())
    }

    /// Resolve a 64-bit NTFS file reference number on `drive` in O(log N) using cached drive
    /// layouts (or daemon RPC when configured). Hard-linked files return all matching paths.
    ///
    /// # Errors
    ///
    /// Returns an error if the drive index cannot be loaded or queried.
    pub fn lookup_frn(
        &mut self,
        drive: DriveLetter,
        frn: u64,
        include_deleted: bool,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<QueryResultRow>> {
        let _guard = info_span!("lookup_frn", drive = %drive, frn).entered();
        if cancel.is_cancelled() {
            return Ok(Vec::new());
        }
        let request = BatchLookupRequest {
            needles: vec![frn.to_string()],
            mode: BatchLookupMode::Frn,
            drive_letter_pattern: DriveLetterPattern(drive.to_string()),
            include_deleted,
            ..BatchLookupRequest::default()
        };
        let mut rows = Vec::new();
        match self.backend {
            QuerySessionBackend::Local => {
                let _ =
                    self.cached_drive(drive)?
                        .visit_batch_hits(&request, &[], cancel, |hit| {
                            rows.push(QueryResultRow {
                                path: hit.path,
                                has_deleted_entries: hit.has_deleted_entries,
                                is_filtered: false,
                                frn: hit.frn,
                                size_bytes: hit.size_bytes,
                                modified_unix_ms: hit.modified_unix_ms,
                            });
                            Ok(ControlFlow::Continue(()))
                        })?;
            }
            QuerySessionBackend::DaemonRpc => {
                let mut collect = |hit: BatchLookupHit| {
                    rows.push(QueryResultRow {
                        path: hit.path,
                        has_deleted_entries: hit.has_deleted_entries,
                        is_filtered: false,
                        frn: hit.frn,
                        size_bytes: hit.size_bytes,
                        modified_unix_ms: hit.modified_unix_ms,
                    });
                    Ok(ControlFlow::Continue(()))
                };
                QueryRuntime::daemon_rpc().visit_batch_hits_dyn(request, cancel, &mut collect)?;
            }
        }
        Ok(rows)
    }

    /// Return the newest `modified_unix_ms` among live entries under `prefix`, excluding any
    /// entry with a path segment below `prefix` matching `excluded_segments` (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns an error if `prefix` is not an absolute Windows drive path or if querying fails.
    pub fn subtree_max_modified_unix_ms(
        &mut self,
        prefix: impl AsRef<Path>,
        excluded_segments: &[&str],
        cancel: &CancellationScope,
    ) -> eyre::Result<Option<i64>> {
        let _guard = info_span!("subtree_max_modified_unix_ms").entered();
        cancel.bail_if_cancelled()?;
        let raw = prefix.as_ref().to_string_lossy();
        let trimmed = raw
            .strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix(r"\??\"))
            .unwrap_or(raw.as_ref());
        let drive = DriveLetter::from_absolute_windows_path(Path::new(trimmed))?;
        let prefix_components = trimmed
            .split(['\\', '/'])
            .filter(|segment| !segment.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let excluded = excluded_segments
            .iter()
            .map(|segment| segment.to_lowercase())
            .collect::<Vec<_>>();

        match self.backend {
            QuerySessionBackend::Local => self.cached_drive(drive)?.subtree_max_modified_unix_ms(
                &prefix_components,
                &excluded,
                cancel,
            ),
            QuerySessionBackend::DaemonRpc => {
                let plan = QueryPlan {
                    r#in: vec![trimmed.to_owned()],
                    drive_letter_pattern: DriveLetterPattern(drive.to_string()),
                    ..QueryPlan::default()
                };
                let prefix_depth = prefix_components.len();
                let mut max_modified: Option<i64> = None;
                self.visit_rows(plan, cancel, |row| {
                    if row.has_deleted_entries {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let Some(modified) = row.modified_unix_ms else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    if max_modified.is_some_and(|current| modified <= current) {
                        return Ok(ControlFlow::Continue(()));
                    }
                    if !excluded.is_empty()
                        && row
                            .path
                            .as_str()
                            .split(['\\', '/'])
                            .filter(|segment| !segment.is_empty())
                            .skip(prefix_depth)
                            .any(|segment| {
                                let lower = segment.to_lowercase();
                                excluded.iter().any(|item| item == &lower)
                            })
                    {
                        return Ok(ControlFlow::Continue(()));
                    }
                    max_modified = Some(modified);
                    Ok(ControlFlow::Continue(()))
                })?;
                Ok(max_modified)
            }
        }
    }

    fn visit_published_index_batch_hits(
        &mut self,
        request: &BatchLookupRequest,
        cancel: &CancellationScope,
        mut visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_published_index_batch_hits").entered();
        let scopes = resolve_query_scopes(&request.r#in)?;
        let drive_letters = request
            .drive_letter_pattern
            .into_drive_letters_for_scope_roots(scopes.iter().map(|scope| scope.root.as_path()))?;
        let skip_missing =
            request.drive_letter_pattern.as_ref().trim() == "*" && request.r#in.is_empty();
        let drive_letters = self.select_available_drives(drive_letters, skip_missing)?;

        for drive in drive_letters {
            let _guard = info_span!("visit_drive_batch_hits", drive = %drive).entered();
            if cancel.is_cancelled() {
                break;
            }
            let control_flow = self
                .cached_drive(drive)?
                .visit_batch_hits(request, &scopes, cancel, &mut visit)
                .wrap_err_with(|| {
                    format!("failed batch-querying cached published index for drive {drive}")
                })?;
            if control_flow == ControlFlow::Break(()) {
                break;
            }
        }
        Ok(())
    }

    fn select_available_drives(
        &self,
        drive_letters: Vec<DriveLetter>,
        skip_missing: bool,
    ) -> eyre::Result<Vec<DriveLetter>> {
        let mut selected_drives = Vec::with_capacity(drive_letters.len());
        for drive in drive_letters {
            if skip_missing && !self.published_index_cache.contains_key(&drive) {
                let path = DriveArtifactInfo::new(&self.sync_dir, drive).base_index_path;
                match std::fs::metadata(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tracing::warn!(drive = %drive, index_path = %path.display(),
                            "Skipping drive without a search index for wildcard query");
                        continue;
                    }
                    Err(error) => {
                        return Err(error).wrap_err_with(|| {
                            format!(
                                "Failed inspecting search index for drive {drive} at {}",
                                path.display()
                            )
                        });
                    }
                    Ok(_) => {}
                }
            }
            selected_drives.push(drive);
        }
        Ok(selected_drives)
    }

    fn visit_published_index_rows(
        &mut self,
        query_plan: &QueryPlan,
        cancel: &CancellationScope,
        visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<()> {
        let _guard = info_span!("visit_published_index_rows").entered();
        let scopes = resolve_query_scopes(&query_plan.r#in)?;
        let drive_letters = query_plan
            .drive_letter_pattern
            .into_drive_letters_for_scope_roots(scopes.iter().map(|scope| scope.root.as_path()))?;
        self.visit_selected_published_index_rows(query_plan, cancel, drive_letters, visit)
    }

    // Keep OS drive enumeration separate so selection policy can be exercised
    // with tiny cached fixtures, independently of the machine's mounted drives.
    fn visit_selected_published_index_rows(
        &mut self,
        query_plan: &QueryPlan,
        cancel: &CancellationScope,
        drive_letters: Vec<DriveLetter>,
        mut visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<()> {
        let skip_missing =
            query_plan.drive_letter_pattern.as_ref().trim() == "*" && query_plan.r#in.is_empty();
        let drive_letters = self.select_available_drives(drive_letters, skip_missing)?;
        let filter = QueryRowFilter::new(query_plan)?;

        for &drive in &drive_letters {
            let _guard = info_span!("visit_drive_rows", drive = %drive).entered();
            if cancel.is_cancelled() {
                break;
            }

            let control_flow = self
                .cached_drive(drive)?
                .visit_rows(query_plan, &filter, cancel, &mut visit)
                .wrap_err_with(|| {
                    format!("failed querying cached published index for drive {drive}")
                })?;
            if control_flow == ControlFlow::Break(()) {
                break;
            }
        }

        Ok(())
    }

    fn cached_drive(&mut self, drive: DriveLetter) -> eyre::Result<&CachedPublishedDriveQuery> {
        if !self.published_index_cache.contains_key(&drive) {
            let cache = CachedPublishedDriveQuery::load(drive, &self.sync_dir)?;
            self.published_index_cache.insert(drive, cache);
        }

        self.published_index_cache
            .get(&drive)
            .wrap_err_with(|| format!("missing cached published query state for drive {drive}"))
    }
}

impl CachedPublishedDriveQuery {
    fn load(drive: DriveLetter, sync_dir: &std::path::Path) -> eyre::Result<Self> {
        let paths = DriveArtifactInfo::new(sync_dir, drive);
        paths.require_base_search_index()?;

        let base_index = MappedSearchIndex::open(&paths.base_index_path).wrap_err_with(|| {
            format!(
                "Failed loading base search index for drive {} from {}",
                drive,
                paths.base_index_path.display()
            )
        })?;

        let base_layout = SearchIndexBytes::new(base_index.bytes())
            .parse_trusted_layout()
            .wrap_err_with(|| {
                format!("Failed preparing cached base search index for drive {drive}")
            })?;
        let overlay_index = base_index
            .matching_overlay(&paths)?
            .map(|mapped| {
                let layout = SearchIndexBytes::new(mapped.bytes())
                    .parse_trusted_layout()
                    .wrap_err_with(|| {
                        format!("Failed preparing cached overlay search index for drive {drive}")
                    })?;
                eyre::Ok((mapped, layout))
            })
            .transpose()?;

        Ok(Self {
            drive,
            base_index,
            base_layout,
            overlay_index,
        })
    }

    fn visit_rows(
        &self,
        query_plan: &QueryPlan,
        filter: &QueryRowFilter,
        cancel: &CancellationScope,
        mut visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<ControlFlow<()>> {
        let _guard = info_span!("visit_rows", drive = %self.drive).entered();
        if cancel.is_cancelled() {
            return Ok(ControlFlow::Break(()));
        }

        let base_parsed = ParsedSearchIndex::from_cached_layout(
            self.base_index.bytes(),
            self.base_layout.clone(),
        )
        .wrap_err_with(|| {
            format!(
                "failed preparing cached base index for drive {}",
                self.drive
            )
        })?;
        let overlay_parsed = self
            .overlay_index
            .as_ref()
            .map(|(mapped, layout)| {
                ParsedSearchIndex::from_cached_layout(mapped.bytes(), layout.clone())
            })
            .transpose()
            .wrap_err_with(|| {
                format!(
                    "failed preparing cached overlay index for drive {}",
                    self.drive
                )
            })?;
        let (_loaded_rows, control_flow) = visit_merged_parsed_search_index_rows(
            &base_parsed,
            overlay_parsed.as_ref(),
            query_plan,
            filter.scopes(),
            Some(cancel),
            |row| {
                let Some(row) = filter.classify_and_match(row) else {
                    return Ok(ControlFlow::Continue(()));
                };
                visit(row)
            },
        )
        .wrap_err_with(|| format!("failed querying cached index for drive {}", self.drive))?;
        Ok(control_flow)
    }

    fn visit_batch_hits(
        &self,
        request: &BatchLookupRequest,
        scopes: &[QueryScope],
        cancel: &CancellationScope,
        visit: impl FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<()>>,
    ) -> eyre::Result<ControlFlow<()>> {
        let _guard = info_span!("visit_batch_hits", drive = %self.drive).entered();
        if cancel.is_cancelled() {
            return Ok(ControlFlow::Break(()));
        }

        let base_parsed = ParsedSearchIndex::from_cached_layout(
            self.base_index.bytes(),
            self.base_layout.clone(),
        )
        .wrap_err_with(|| {
            format!(
                "failed preparing cached base index for drive {}",
                self.drive
            )
        })?;
        let overlay_parsed = self
            .overlay_index
            .as_ref()
            .map(|(mapped, layout)| {
                ParsedSearchIndex::from_cached_layout(mapped.bytes(), layout.clone())
            })
            .transpose()
            .wrap_err_with(|| {
                format!(
                    "failed preparing cached overlay index for drive {}",
                    self.drive
                )
            })?;
        visit_merged_batch_lookup_hits(
            &base_parsed,
            overlay_parsed.as_ref(),
            request,
            scopes,
            Some(cancel),
            visit,
        )
        .wrap_err_with(|| {
            format!(
                "failed batch-querying cached index for drive {}",
                self.drive
            )
        })
    }

    fn subtree_max_modified_unix_ms(
        &self,
        prefix_components: &[String],
        excluded_segments: &[String],
        cancel: &CancellationScope,
    ) -> eyre::Result<Option<i64>> {
        let base_parsed = ParsedSearchIndex::from_cached_layout(
            self.base_index.bytes(),
            self.base_layout.clone(),
        )
        .wrap_err_with(|| {
            format!(
                "failed preparing cached base index for drive {}",
                self.drive
            )
        })?;
        let overlay_parsed = self
            .overlay_index
            .as_ref()
            .map(|(mapped, layout)| {
                ParsedSearchIndex::from_cached_layout(mapped.bytes(), layout.clone())
            })
            .transpose()
            .wrap_err_with(|| {
                format!(
                    "failed preparing cached overlay index for drive {}",
                    self.drive
                )
            })?;
        ParsedSearchIndex::merged_subtree_max_modified_unix_ms(
            &base_parsed,
            overlay_parsed.as_ref(),
            prefix_components,
            excluded_segments,
            Some(cancel),
        )
    }
}

#[cfg(test)]
mod tests;
