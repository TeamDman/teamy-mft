mod journal_replay;

use crate::cli::RecoveryCommand;
use crate::domain::DirectoryExclusivityGuard;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::machine::ObservedUsnEvent;
use crate::machine::config::OVERLAY_SEARCH_INDEX_TEMP_FILE_EXTENSION;
use crate::machine::config::PublishedCheckpoint;
use crate::machine::config::current_unix_ms;
use crate::machine::config::save_checkpoint;
use crate::machine::ipc::MachineError;
use crate::machine::usn::VolumeUsnJournalHandle;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupRequest;
use crate::query::Pathlike;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QueryRowFilter;
use crate::query::QueryScope;
use crate::query::visit_merged_batch_lookup_hits;
use crate::query::visit_merged_parsed_search_index_rows;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::MappedSearchIndex;
use crate::search_index::PublishedDriveIndexes;
use crate::search_index::PublishedIndexRevision;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::search_index_bytes::CachedSearchIndexLayout;
use crate::search_index::search_index_bytes::ParsedSearchIndex;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::windows_utils::storage::DriveLetterPattern;
use eyre::Context;
use eyre::ContextCompat;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::io::Write;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::info;
use tracing::instrument;
use uuid::Uuid;

/// A mapped base index plus journal mutations applied since its captured cursor.
///
/// Queries merge base rows with cumulative path overrides. Publication writes those
/// overrides, record replacements and the applied cursor together; the JSON status
/// file is derived data and does not control replay after restart.
#[derive(Debug)]
pub struct LiveDriveState {
    pub drive_letter: DriveLetter,
    sync_dir: PathBuf,
    pub paths: DriveArtifactInfo,
    base_index: MappedSearchIndex,
    base_layout: CachedSearchIndexLayout,
    generation: Uuid,
    published_revision: PublishedIndexRevision,
    snapshot_usn: u64,
    published_last_usn: u64,
    cursor: IndexedJournalCursor,
    current_graph: IndexedDriveGraph,
    delta_records: FxHashMap<u64, IndexedFileRecord>,
    overlay_rows: BTreeMap<Pathlike, bool>,
    overlay_index_bytes_cache: Option<Vec<u8>>,
    overlay_layout_cache: Option<CachedSearchIndexLayout>,
    published_dirty: bool,
}

impl LiveDriveState {
    /// Resume persisted state, then catch up to a captured journal tail.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable index, incompatible volume/journal identity,
    /// expired unapplied history, failed reconciliation or cancellation.
    #[instrument(level = "debug", skip_all, fields(drive = %paths.drive_letter))]
    pub fn load(
        sync_dir: &Path,
        mut paths: DriveArtifactInfo,
        cancel: &CancellationScope,
    ) -> eyre::Result<Self> {
        let indexes = loop {
            let indexes = PublishedDriveIndexes::open(paths, cancel)?;
            // Reject expired history before decoding the graph, using the same pinned files.
            let preflight = (|| -> eyre::Result<()> {
                let saved = SearchIndexBytes::new(
                    indexes.overlay.as_ref().unwrap_or(&indexes.base).bytes(),
                )
                .journal_cursor()?
                .wrap_err("Published index has no journal cursor; rebuild its snapshot")?;
                let journal = VolumeUsnJournalHandle::open(indexes.paths.drive_letter)?;
                eyre::ensure!(
                    journal.volume_serial_number()? == saved.volume_serial_number,
                    "Volume identity changed for drive {}; rebuild its snapshot",
                    indexes.paths.drive_letter
                );
                journal.query_cursor()?.validate_applied(
                    indexes.paths.drive_letter,
                    saved.journal_id,
                    saved.next_usn,
                )
            })();
            if let Err(error) = preflight {
                cancel.bail_if_cancelled()?;
                if PublishedIndexRevision::load(&indexes.paths)? != indexes.revision {
                    paths = indexes.paths;
                    continue;
                }
                return Err(error);
            }
            break indexes;
        };
        let mut state = Self::resume_from_indexes(sync_dir, indexes, cancel)?;
        state.refresh(cancel)?;
        Ok(state)
    }

    fn resume_from_indexes(
        sync_dir: &Path,
        indexes: PublishedDriveIndexes,
        cancel: &CancellationScope,
    ) -> eyre::Result<Self> {
        cancel.bail_if_cancelled()?;
        let PublishedDriveIndexes {
            paths,
            base: base_index,
            overlay,
            revision: published_revision,
        } = indexes;
        let Some(IndexState::Base(snapshot)) =
            SearchIndexBytes::new(base_index.bytes()).state_with_cancel(cancel)?
        else {
            eyre::bail!(
                "Drive {} has no persisted identity graph; rebuild with `{}`",
                paths.drive_letter,
                RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(
                    paths.drive_letter.to_string()
                ))
                .render()?
            );
        };
        eyre::ensure!(
            snapshot.graph.drive_letter == paths.drive_letter
                && base_index.header.drive_letter == paths.drive_letter,
            "Persisted index belongs to a different drive"
        );
        let Some(mut cursor) = snapshot.journal else {
            eyre::bail!(
                "Drive {} has no indexed journal position; rebuild its snapshot with `{}`",
                paths.drive_letter,
                RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(
                    paths.drive_letter.to_string()
                ))
                .render()?
            );
        };
        let snapshot_usn = cursor.next_usn;
        let mut graph = snapshot.graph;
        let mut delta_records = FxHashMap::default();
        let mut overlay_rows = BTreeMap::new();
        if let Some(overlay) = overlay {
            let Some(IndexState::Overlay(delta)) =
                SearchIndexBytes::new(overlay.bytes()).state_with_cancel(cancel)?
            else {
                eyre::bail!("Published overlay is missing its replay state");
            };
            let saved = delta
                .journal
                .wrap_err("Published overlay is missing its applied journal cursor")?;
            eyre::ensure!(
                saved.volume_serial_number == cursor.volume_serial_number
                    && saved.journal_id == cursor.journal_id
                    && saved.next_usn >= cursor.next_usn,
                "Published overlay journal position does not continue its base index"
            );
            for (&frn, record) in &delta.records {
                cancel.bail_if_cancelled()?;
                graph.reconcile_record(frn, record.clone())?;
            }
            for row in SearchIndexBytes::new(overlay.bytes()).row_views()? {
                cancel.bail_if_cancelled()?;
                let row = row?.to_owned();
                overlay_rows.insert(row.path, row.has_deleted_entries);
            }
            cursor = saved;
            delta_records = delta.records;
        }
        let base_layout = SearchIndexBytes::new(base_index.bytes()).parse_trusted_layout()?;
        info!(drive = %paths.drive_letter, records = graph.records().len(), applied_usn = cursor.next_usn,
            "Resumed persisted drive index and journal cursor");
        Ok(Self {
            drive_letter: paths.drive_letter,
            sync_dir: sync_dir.to_path_buf(),
            paths,
            base_index,
            base_layout,
            generation: snapshot.generation,
            published_revision,
            snapshot_usn,
            published_last_usn: cursor.next_usn,
            cursor,
            current_graph: graph,
            delta_records,
            overlay_rows,
            overlay_index_bytes_cache: None,
            overlay_layout_cache: None,
            published_dirty: false,
        })
    }

    #[must_use]
    pub fn published_dirty(&self) -> bool {
        self.published_dirty
    }
    #[must_use]
    pub fn published_last_usn(&self) -> u64 {
        self.published_last_usn
    }
    #[must_use]
    pub fn snapshot_usn(&self) -> u64 {
        self.snapshot_usn
    }
    #[must_use]
    pub fn current_next_usn(&self) -> u64 {
        self.cursor.next_usn
    }

    /// Observe events through the same incremental state used by queries.
    ///
    /// # Errors
    ///
    /// Returns an error if journal continuity or targeted reconciliation fails.
    pub fn observe_usn_events_with_cancel(
        &mut self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<ObservedUsnEvent>> {
        self.refresh_published_state(cancel)?;
        let journal = VolumeUsnJournalHandle::open(self.drive_letter)?;
        self.validate_journal(&journal)?;
        let batch =
            journal.read_available_since(self.cursor.next_usn, self.cursor.journal_id, cancel)?;
        let events = self.apply_batch(batch, cancel, |frn| journal.read_file_record(frn))?;
        let mut memo = FxHashMap::default();
        let mut observed = Vec::with_capacity(events.len());
        for event in events {
            cancel.bail_if_cancelled()?;
            let projected_paths = self
                .current_graph
                .projected_paths_for(event.frn, &mut memo, &mut FxHashSet::default())
                .into_iter()
                .map(|entry| PathBuf::from(entry.path.to_string()))
                .collect();
            observed.push(ObservedUsnEvent {
                drive_letter: self.drive_letter,
                frn: event.frn,
                parent_frn: event.parent_frn,
                usn: event.usn,
                reason: event.reason,
                reason_names: event.reason_names(),
                is_directory: event.is_directory(),
                name: event.name,
                projected_paths,
            });
        }
        Ok(observed)
    }

    /// # Errors
    ///
    /// Returns an error if journal continuity, replay or cancellation prevents catch-up.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter, applied_usn = self.cursor.next_usn))]
    pub fn refresh(&mut self, cancel: &CancellationScope) -> eyre::Result<()> {
        self.refresh_published_state(cancel)?;
        let journal = VolumeUsnJournalHandle::open(self.drive_letter)?;
        self.validate_journal(&journal)?;
        let batch =
            journal.read_available_since(self.cursor.next_usn, self.cursor.journal_id, cancel)?;
        self.apply_batch(batch, cancel, |frn| journal.read_file_record(frn))?;
        Ok(())
    }

    fn refresh_published_state(&mut self, cancel: &CancellationScope) -> eyre::Result<()> {
        cancel.bail_if_cancelled()?;
        if PublishedIndexRevision::load(&self.paths)? != self.published_revision {
            let indexes = PublishedDriveIndexes::open(self.paths.clone(), cancel)?;
            *self = Self::resume_from_indexes(&self.sync_dir, indexes, cancel)?;
        }
        Ok(())
    }

    fn validate_journal(&self, journal: &VolumeUsnJournalHandle) -> eyre::Result<()> {
        eyre::ensure!(
            journal.volume_serial_number()? == self.cursor.volume_serial_number,
            "Volume identity changed for drive {}; rebuild its snapshot",
            self.drive_letter
        );
        journal.query_cursor()?.validate_applied(
            self.drive_letter,
            self.cursor.journal_id,
            self.cursor.next_usn,
        )
    }

    /// # Errors
    ///
    /// Returns an error if filter discovery or the persisted base/overlay query fails.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter, query = ?request.query))]
    pub fn query(
        &mut self,
        request: &QueryPlan,
        cancel: &CancellationScope,
    ) -> Result<Vec<QueryResultRow>, MachineError> {
        if cancel.is_cancelled() {
            return Ok(Vec::new());
        }
        let filter = QueryRowFilter::new(request)
            .map_err(|error| MachineError::request_invalid(format!("{error:#}")))?;
        self.query_indexed_with_cancel(request, &filter, cancel)
    }

    fn ensure_overlay_cache(&mut self, cancel: &CancellationScope) -> eyre::Result<()> {
        if self.overlay_index_bytes_cache.is_some() && self.overlay_layout_cache.is_some() {
            return Ok(());
        }
        cancel.bail_if_cancelled()?;
        let rows = self
            .overlay_rows
            .iter()
            .map(|(path, &has_deleted_entries)| SearchIndexPathRow {
                path: path.clone(),
                has_deleted_entries,
            })
            .collect::<Vec<_>>();
        let bytes = SearchIndexBytesMut::from_owned_rows(
            SearchIndexHeader::new(
                self.drive_letter,
                self.base_index.header.source_mft_len,
                u64::try_from(rows.len())?,
            ),
            rows,
        )?
        .with_state(IndexState::Overlay(IndexedDriveDelta {
            base_generation: self.generation,
            journal: Some(self.cursor),
            records: self.delta_records.clone(),
        }))
        .into_inner_with_cancel(cancel)?;
        cancel.bail_if_cancelled()?;
        let layout = SearchIndexBytes::new(&bytes).parse_trusted_layout()?;
        self.overlay_index_bytes_cache = Some(bytes);
        self.overlay_layout_cache = Some(layout);
        Ok(())
    }

    fn query_indexed_with_cancel(
        &mut self,
        request: &QueryPlan,
        filter: &QueryRowFilter,
        cancel: &CancellationScope,
    ) -> Result<Vec<QueryResultRow>, MachineError> {
        let result = (|| -> eyre::Result<Vec<QueryResultRow>> {
            self.ensure_overlay_cache(cancel)?;
            let base = ParsedSearchIndex::from_cached_layout(
                self.base_index.bytes(),
                self.base_layout.clone(),
            )?;
            let overlay = ParsedSearchIndex::from_cached_layout(
                self.overlay_index_bytes_cache
                    .as_deref()
                    .wrap_err("Missing overlay cache")?,
                self.overlay_layout_cache
                    .clone()
                    .wrap_err("Missing overlay layout cache")?,
            )?;
            let limit = request.limit.get();
            let mut rows = Vec::with_capacity(limit.unwrap_or_default());
            let (_loaded_rows, _flow) = visit_merged_parsed_search_index_rows(
                &base,
                Some(&overlay),
                request,
                filter.scopes(),
                Some(cancel),
                |row| {
                    if let Some(row) = filter.classify_and_match(row) {
                        rows.push(row);
                        if limit.is_some_and(|limit| rows.len() >= limit) {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            Ok(rows)
        })();
        result.map_err(|error| MachineError::degraded(format!("{error:#}")))
    }

    /// Resolve a multi-needle [`BatchLookupRequest`] against this drive's cached base and
    /// live overlay indexes.
    ///
    /// # Errors
    ///
    /// Returns an error if the base or overlay batch lookup fails.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter, needles = request.needles.len()))]
    pub(crate) fn query_batch(
        &mut self,
        request: &BatchLookupRequest,
        scopes: &[QueryScope],
        cancel: &CancellationScope,
    ) -> Result<Vec<BatchLookupHit>, MachineError> {
        if cancel.is_cancelled() || request.needles.is_empty() {
            return Ok(Vec::new());
        }
        let result = (|| -> eyre::Result<Vec<BatchLookupHit>> {
            self.ensure_overlay_cache(cancel)?;
            let base = ParsedSearchIndex::from_cached_layout(
                self.base_index.bytes(),
                self.base_layout.clone(),
            )?;
            let overlay = ParsedSearchIndex::from_cached_layout(
                self.overlay_index_bytes_cache
                    .as_deref()
                    .wrap_err("Missing overlay cache")?,
                self.overlay_layout_cache
                    .clone()
                    .wrap_err("Missing overlay layout cache")?,
            )?;
            let mut hits = Vec::new();
            let _ = visit_merged_batch_lookup_hits(
                &base,
                Some(&overlay),
                request,
                scopes,
                Some(cancel),
                |hit| {
                    hits.push(hit);
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            Ok(hits)
        })();
        result.map_err(|error| MachineError::degraded(format!("{error:#}")))
    }

    /// Commit graph changes, path overrides and their applied cursor in one index replacement.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization, publication, status writing or cancellation fails.
    #[instrument(level = "info", skip_all, fields(drive = %self.drive_letter, applied_usn = self.cursor.next_usn))]
    pub fn flush_published(&mut self, cancel: &CancellationScope) -> eyre::Result<()> {
        cancel.bail_if_cancelled()?;
        let start = Instant::now();
        info!(
            drive = %self.drive_letter,
            overlay_row_count = self.overlay_rows.len(),
            "Flushing overlay index and checkpoint"
        );
        let _publication_guard = DirectoryExclusivityGuard::acquire(&self.sync_dir)?;
        eyre::ensure!(
            PublishedIndexRevision::load(&self.paths)? == self.published_revision,
            "Published index changed; reload before flushing live updates"
        );
        self.ensure_overlay_cache(cancel)?;
        let bytes = self
            .overlay_index_bytes_cache
            .as_deref()
            .wrap_err("Missing overlay cache")?;
        let temp_path = self
            .paths
            .overlay_index_path
            .with_extension(OVERLAY_SEARCH_INDEX_TEMP_FILE_EXTENSION);
        cancel.bail_if_cancelled()?;
        let mut file = std::fs::File::create(&temp_path)?;
        let staged = (|| {
            CancellableWriter::new(&mut file, cancel).write_all(bytes)?;
            cancel.bail_if_cancelled()?;
            file.sync_all()?;
            cancel.bail_if_cancelled()?;
            eyre::Ok(())
        })();
        drop(file);
        if staged.is_err() && cancel.bail_if_cancelled().is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        staged?;
        std::fs::rename(&temp_path, &self.paths.overlay_index_path)
            .wrap_err("Failed atomically publishing drive overlay and cursor")?;
        self.published_revision = PublishedIndexRevision::load(&self.paths)?;
        // This JSON is derived status; resume uses the cursor embedded above.
        save_checkpoint(
            &self.paths.checkpoint_path,
            &PublishedCheckpoint {
                drive_letter: self.drive_letter,
                volume_serial_number: Some(self.cursor.volume_serial_number),
                journal_id: Some(self.cursor.journal_id),
                snapshot_usn: Some(self.snapshot_usn),
                last_usn: Some(self.cursor.next_usn),
                published_at_unix_ms: current_unix_ms(),
                overlay_row_count: u64::try_from(self.overlay_rows.len())?,
                base_index_version: SEARCH_INDEX_VERSION,
            },
        )?;
        self.published_last_usn = self.cursor.next_usn;
        self.published_dirty = false;
        info!(
            drive = %self.drive_letter,
            overlay_row_count = self.overlay_rows.len(),
            published_last_usn = self.published_last_usn,
            elapsed_ms = start.elapsed().as_millis(),
            "Flushed overlay index and checkpoint"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;
