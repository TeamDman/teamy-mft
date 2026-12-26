use super::LiveDriveState;
use crate::machine::usn::UsnEvent;
use crate::machine::usn::UsnReadBatch;
use crate::search_index::IndexedFileRecord;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use teamy_cancellation::CancellationScope;
use tracing::debug;

// Keep batch rollback and cursor advancement together; publication remains on LiveDriveState.
impl LiveDriveState {
    #[expect(
        clippy::too_many_lines,
        reason = "batch application keeps rollback and cursor commit in one visible transaction"
    )]
    pub(super) fn apply_batch(
        &mut self,
        batch: UsnReadBatch,
        cancel: &CancellationScope,
        mut read_record: impl FnMut(u64) -> eyre::Result<Option<IndexedFileRecord>>,
    ) -> eyre::Result<Vec<UsnEvent>> {
        cancel.bail_if_cancelled()?;
        eyre::ensure!(
            batch.next_usn >= self.cursor.next_usn,
            "Journal batch moved backwards"
        );
        let mut will_be_tracked = FxHashSet::default();
        let events = batch
            .events
            .into_iter()
            .filter(|event| {
                if event.usn < self.cursor.next_usn || event.usn >= batch.next_usn {
                    return false;
                }
                if event.affects_topology() {
                    will_be_tracked.insert(event.frn);
                    return true;
                }
                event.affects_metadata()
                    && (self.current_graph.records().contains_key(&event.frn)
                        || will_be_tracked.contains(&event.frn))
            })
            .collect::<Vec<_>>();
        // Resolve ambiguous link/rename events and closed data mutations before mutating the graph.
        let mut reconciled = FxHashMap::default();
        let mut metadata_reconciled = FxHashMap::default();
        for event in &events {
            cancel.bail_if_cancelled()?;
            if event.requires_record_reconciliation() && !reconciled.contains_key(&event.frn) {
                reconciled.insert(event.frn, read_record(event.frn)?);
            } else if event.should_reconcile_metadata()
                && !reconciled.contains_key(&event.frn)
                && !metadata_reconciled.contains_key(&event.frn)
            {
                match read_record(event.frn) {
                    Ok(record) => {
                        cancel.bail_if_cancelled()?;
                        metadata_reconciled.insert(event.frn, record);
                    }
                    Err(error) => {
                        cancel.bail_if_cancelled()?;
                        debug!(
                            drive = %self.drive_letter,
                            frn = event.frn,
                            error = %error,
                            "Skipping best-effort metadata reconciliation after native record read error"
                        );
                        metadata_reconciled.insert(event.frn, None);
                    }
                }
            }
        }
        let mut affected = self.current_graph.affected_frns(
            events
                .iter()
                .filter(|event| event.affects_topology())
                .map(|event| event.frn),
        );
        affected.extend(events.iter().map(|event| event.frn));
        let mut changed_paths = FxHashSet::default();
        let mut memo = FxHashMap::default();
        for &frn in &affected {
            cancel.bail_if_cancelled()?;
            changed_paths.extend(
                self.current_graph
                    .projected_paths_for(frn, &mut memo, &mut FxHashSet::default())
                    .into_iter()
                    .map(|entry| entry.path),
            );
        }
        let originals = events
            .iter()
            .map(|event| {
                (
                    event.frn,
                    self.current_graph.records().get(&event.frn).cloned(),
                )
            })
            .collect::<FxHashMap<_, _>>();
        let applied = (|| -> eyre::Result<_> {
            for event in &events {
                cancel.bail_if_cancelled()?;
                if event.affects_topology() {
                    if event.requires_record_reconciliation() {
                        let record = reconciled
                            .get(&event.frn)
                            .cloned()
                            .flatten()
                            .unwrap_or_else(|| {
                                let mut record = self
                                    .current_graph
                                    .records()
                                    .get(&event.frn)
                                    .cloned()
                                    .unwrap_or(IndexedFileRecord {
                                        is_directory: event.is_directory(),
                                        modified_unix_ms: event.timestamp_unix_ms,
                                        size_bytes: None,
                                        links: Vec::new(),
                                    });
                                for link in &mut record.links {
                                    link.is_deleted = true;
                                }
                                record
                            });
                        self.current_graph.reconcile_record(event.frn, record)?;
                    } else {
                        self.current_graph.apply_event(event)?;
                        if let Some(Some(fresh)) = metadata_reconciled.get(&event.frn) {
                            self.current_graph.update_record_metadata(
                                event.frn,
                                fresh.modified_unix_ms.or(event.timestamp_unix_ms),
                                Some(fresh.size_bytes),
                            );
                        }
                    }
                } else if let Some(Some(fresh)) = metadata_reconciled.get(&event.frn) {
                    self.current_graph.update_record_metadata(
                        event.frn,
                        fresh.modified_unix_ms.or(event.timestamp_unix_ms),
                        Some(fresh.size_bytes),
                    );
                } else {
                    self.current_graph.update_record_metadata(
                        event.frn,
                        event.timestamp_unix_ms,
                        None,
                    );
                }
            }
            let mut memo = FxHashMap::default();
            let mut after = self.current_graph.affected_frns(
                events
                    .iter()
                    .filter(|event| event.affects_topology())
                    .map(|event| event.frn),
            );
            after.extend(events.iter().map(|event| event.frn));
            for frn in after.union(&affected) {
                cancel.bail_if_cancelled()?;
                changed_paths.extend(
                    self.current_graph
                        .projected_paths_for(*frn, &mut memo, &mut FxHashSet::default())
                        .into_iter()
                        .map(|entry| entry.path),
                );
            }
            let mut staged_rows = BTreeMap::new();
            for path in changed_paths {
                cancel.bail_if_cancelled()?;
                // A different record or sequence may still own the path after a deletion.
                let row = self.current_graph.path_row(&path);
                staged_rows.insert(path, row);
            }
            Ok(staged_rows)
        })();
        let staged_rows = match applied {
            Ok(applied) => applied,
            Err(error) => {
                self.current_graph.restore_records(originals);
                return Err(error);
            }
        };
        for event in &events {
            if let Some(record) = self.current_graph.records().get(&event.frn) {
                self.delta_records.insert(event.frn, record.clone());
            }
        }
        self.overlay_rows.extend(staged_rows);
        if batch.next_usn != self.cursor.next_usn || !events.is_empty() {
            self.cursor.next_usn = batch.next_usn;
            self.overlay_index_bytes_cache = None;
            self.overlay_layout_cache = None;
            self.published_dirty = true;
        }
        debug!(drive = %self.drive_letter, applied_events = events.len(), applied_usn = self.cursor.next_usn,
            "Applied incremental journal batch");
        Ok(events)
    }
}
