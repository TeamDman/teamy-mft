use crate::domain::DriveLetter;
use crate::machine::usn::USN_REASON_BASIC_INFO_CHANGE;
use crate::machine::usn::USN_REASON_CLOSE;
use crate::machine::usn::USN_REASON_DATA_EXTEND;
use crate::machine::usn::USN_REASON_DATA_OVERWRITE;
use crate::machine::usn::USN_REASON_DATA_TRUNCATION;
use crate::machine::usn::USN_REASON_FILE_CREATE;
use crate::machine::usn::USN_REASON_FILE_DELETE;
use crate::machine::usn::USN_REASON_HARD_LINK_CHANGE;
use crate::machine::usn::USN_REASON_RENAME_NEW_NAME;
use crate::machine::usn::USN_REASON_RENAME_OLD_NAME;
use crate::machine::usn::UsnEvent;
use crate::mft::mft_file::MftFile;
use crate::mft::mft_record_reference::MftRecordReference;
use crate::mft::mft_sequence_number::MftSequenceNumber;
use crate::query::Pathlike;
use crate::search_index::IndexedFileLink;
use crate::search_index::IndexedFileRecord;
use crate::search_index::ProjectedIndexPath;
use crate::search_index::SearchIndexPathRow;
use eyre::ContextCompat;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellationScope;
use tracing::warn;

/// File identities and links used to apply changes independently of resolved path rows.
///
/// Keys and parent references include the NTFS reuse sequence, so an old child
/// cannot attach to a different file that later occupies the same MFT slot.
/// Mutations maintain reverse parent/name lookups used to find affected descendants.
/// Deleted links are retained for historical paths; missing parents are allowed
/// but cannot produce a root-connected path. This type performs no live disk reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDriveGraph {
    /// Drive prefix used when projecting paths from the indexed root.
    pub drive_letter: DriveLetter,
    /// Full file reference of the root directory, including its sequence.
    pub root_frn: u64,
    nodes: FxHashMap<u64, IndexedFileRecord>,
    reverse_children: FxHashMap<u64, FxHashMap<String, FxHashSet<u64>>>,
}

impl IndexedDriveGraph {
    /// Read records while keeping parent lookup updates inside graph operations.
    #[must_use]
    pub fn records(&self) -> &FxHashMap<u64, IndexedFileRecord> {
        &self.nodes
    }

    /// Construct a graph after checking its root and each record's link invariants.
    ///
    /// # Errors
    ///
    /// Returns an error if the root is absent, is not a directory or a link is invalid.
    pub fn from_records(
        drive_letter: DriveLetter,
        root_frn: u64,
        nodes: FxHashMap<u64, IndexedFileRecord>,
    ) -> eyre::Result<Self> {
        Self::from_records_inner(drive_letter, root_frn, nodes, None)
    }

    /// Reconstruct parent/name lookups while observing cancellation during decoding.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid records or cancellation.
    pub fn from_records_with_cancel(
        drive_letter: DriveLetter,
        root_frn: u64,
        nodes: FxHashMap<u64, IndexedFileRecord>,
        cancel: &CancellationScope,
    ) -> eyre::Result<Self> {
        Self::from_records_inner(drive_letter, root_frn, nodes, Some(cancel))
    }

    fn from_records_inner(
        drive_letter: DriveLetter,
        root_frn: u64,
        mut nodes: FxHashMap<u64, IndexedFileRecord>,
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<Self> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        eyre::ensure!(
            nodes.get(&root_frn).is_some_and(|node| node.is_directory),
            "Indexed drive root {root_frn} is missing or is not a directory"
        );
        let mut reverse_children = FxHashMap::<u64, FxHashMap<String, FxHashSet<u64>>>::default();
        for (&frn, node) in &mut nodes {
            if let Some(cancel) = cancel {
                node.validate_with_cancel(cancel)?;
            } else {
                node.validate()?;
            }
            node.links.sort_by(|left, right| {
                left.parent_frn
                    .cmp(&right.parent_frn)
                    .then_with(|| left.name.cmp(&right.name))
            });
            for link in &node.links {
                if let Some(cancel) = cancel {
                    cancel.bail_if_cancelled()?;
                }
                reverse_children
                    .entry(link.parent_frn)
                    .or_default()
                    .entry(link.name.clone())
                    .or_default()
                    .insert(frn);
            }
        }
        Ok(Self {
            drive_letter,
            root_frn,
            nodes,
            reverse_children,
        })
    }

    /// Build the identity graph once while creating a full persisted index.
    ///
    /// # Errors
    ///
    /// Returns an error if records are invalid, no root exists or cancellation is requested.
    pub fn from_mft_with_cancel(
        drive_letter: DriveLetter,
        mft_file: &MftFile,
        cancel: &CancellationScope,
    ) -> eyre::Result<Self> {
        Self::from_mft_with_progress(drive_letter, mft_file, cancel, |_, _| {})
    }

    /// Build the identity graph while reporting `(processed_records, total_records)` progress.
    ///
    /// # Errors
    ///
    /// Returns an error if records are invalid, no root exists or cancellation is requested.
    pub fn from_mft_with_progress(
        drive_letter: DriveLetter,
        mft_file: &MftFile,
        cancel: &CancellationScope,
        on_progress: impl Fn(u64, u64) + Send + Sync,
    ) -> eyre::Result<Self> {
        let records = mft_file
            .iter_records()
            .filter(|record| record.len() >= 0x30 && &record[..4] == b"FILE")
            .collect::<Vec<_>>();
        let mut extensions = FxHashMap::<u64, Vec<_>>::default();
        let mut base_records = Vec::with_capacity(records.len());
        for record in &records {
            let base_frn = record.get_base_reference_raw();
            if base_frn != 0 {
                extensions.entry(base_frn).or_default().push(record);
            } else {
                base_records.push(record);
            }
        }
        let total = u64::try_from(base_records.len()).unwrap_or(u64::MAX);
        on_progress(0, total);
        let completed = AtomicU64::new(0);
        let last_report_ms = AtomicU64::new(0);
        let start = Instant::now();
        let nodes = base_records
            .par_chunks(2_048)
            .map(|chunk| {
                let mut local = Vec::with_capacity(chunk.len());
                for record in chunk {
                    cancel.bail_if_cancelled()?;
                    let frn = MftRecordReference::from_parts(
                        record.get_record_number(),
                        MftSequenceNumber::new(record.get_sequence_number()),
                    )
                    .to_raw();
                    local.push(IndexedFileRecord::from_mft_records(
                        record,
                        extensions.get(&frn).into_iter().flatten().copied(),
                    )?);
                }
                let done = completed
                    .fetch_add(u64::try_from(chunk.len()).unwrap_or(0), Ordering::Relaxed)
                    + u64::try_from(chunk.len()).unwrap_or(0);
                let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                let prev_ms = last_report_ms.load(Ordering::Relaxed);
                if elapsed_ms.saturating_sub(prev_ms) >= 60
                    && last_report_ms
                        .compare_exchange(prev_ms, elapsed_ms, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    on_progress(done, total);
                }
                eyre::Ok(local)
            })
            .collect::<eyre::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        on_progress(total, total);
        let root_frn = nodes
            .iter()
            .find(|(frn, node)| {
                frn & MftRecordReference::RECORD_NUMBER_MASK == 5 && node.is_directory
            })
            .map(|(frn, _)| *frn)
            .wrap_err("MFT snapshot missing root directory record")?;
        Self::from_records_with_cancel(drive_letter, root_frn, nodes.into_iter().collect(), cancel)
    }

    /// Return changed records and descendants, including historical deleted links.
    #[must_use]
    pub fn affected_frns(&self, seeds: impl IntoIterator<Item = u64>) -> FxHashSet<u64> {
        let mut pending = seeds.into_iter().collect::<Vec<_>>();
        let mut affected = FxHashSet::default();
        while let Some(frn) = pending.pop() {
            if affected.insert(frn)
                && let Some(children) = self.reverse_children.get(&frn)
            {
                pending.extend(
                    children
                        .values()
                        .flat_map(|references| references.iter().copied()),
                );
            }
        }
        affected
    }

    /// Resolve the live state of one projected path without projecting unrelated records.
    ///
    /// A live owner wins when multiple file references project to the same path.
    /// `None` means no recorded link chain resolves to the path; `Some(false)`
    /// means the path is known only through deleted links.
    #[must_use]
    pub fn path_state(&self, path: &Pathlike) -> Option<bool> {
        let records = self.records_at_path(path);
        (!records.is_empty()).then(|| records.values().any(|&is_live| is_live))
    }

    /// Resolve the winning search-index row (liveness, FRN, mtime, logical size) for one path.
    ///
    /// Live owners take precedence over deleted history; ties among equally live owners pick the
    /// highest file reference number deterministically.
    #[must_use]
    pub fn path_row(&self, path: &Pathlike) -> SearchIndexPathRow {
        let winner = self.records_at_path(path).into_iter().max_by(
            |&(left_frn, left_live), &(right_frn, right_live)| {
                left_live
                    .cmp(&right_live)
                    .then_with(|| left_frn.cmp(&right_frn))
            },
        );
        match winner {
            Some((frn, is_live)) => {
                let node = &self.nodes[&frn];
                SearchIndexPathRow {
                    path: path.clone(),
                    has_deleted_entries: !is_live,
                    frn: Some(frn),
                    modified_unix_ms: node.modified_unix_ms,
                    size_bytes: if node.is_directory {
                        None
                    } else {
                        node.size_bytes
                    },
                }
            }
            None => SearchIndexPathRow {
                path: path.clone(),
                has_deleted_entries: true,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
        }
    }

    /// Find all live and historical file identities at one path without a full projection.
    /// Each result value says whether that identity has a live chain to the path.
    #[must_use]
    pub fn records_at_path(&self, path: &Pathlike) -> FxHashMap<u64, bool> {
        let root = format!("{}:\\", self.drive_letter);
        let Some(relative) = path.as_str().strip_prefix(&root) else {
            return FxHashMap::default();
        };
        let mut parents = FxHashMap::default();
        parents.insert(self.root_frn, true);
        if relative.is_empty() {
            return parents;
        }
        for component in relative.split('\\') {
            let mut matching = FxHashMap::<u64, bool>::default();
            for (parent_frn, parent_is_live) in parents {
                let Some(children) = self
                    .reverse_children
                    .get(&parent_frn)
                    .and_then(|names| names.get(component))
                else {
                    continue;
                };
                for &child_frn in children {
                    for link in &self.nodes[&child_frn].links {
                        if link.parent_frn == parent_frn && link.name == component {
                            let is_live = parent_is_live && !link.is_deleted;
                            matching
                                .entry(child_frn)
                                .and_modify(|existing| *existing |= is_live)
                                .or_insert(is_live);
                        }
                    }
                }
            }
            if matching.is_empty() {
                return matching;
            }
            parents = matching;
        }
        parents
    }

    /// Apply unambiguous journal topology changes to the stored links.
    /// Callers resolve hard-link changes and accumulated rename reasons through a
    /// native record read, then pass that complete record to `reconcile_record`.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid name or a hard-link change requiring record reconciliation.
    pub fn apply_event(&mut self, event: &UsnEvent) -> eyre::Result<()> {
        eyre::ensure!(
            event.reason & USN_REASON_HARD_LINK_CHANGE == 0,
            "Hard-link change for file reference {} requires record reconciliation",
            event.frn
        );
        let mut node = self
            .nodes
            .get(&event.frn)
            .cloned()
            .unwrap_or_else(|| IndexedFileRecord {
                is_directory: event.is_directory(),
                modified_unix_ms: None,
                size_bytes: None,
                links: Vec::new(),
            });
        node.is_directory = event.is_directory();
        if node.is_directory {
            node.size_bytes = None;
        }
        if let Some(timestamp_unix_ms) = event.timestamp_unix_ms
            && event.reason
                & (USN_REASON_FILE_CREATE
                    | USN_REASON_DATA_OVERWRITE
                    | USN_REASON_DATA_EXTEND
                    | USN_REASON_DATA_TRUNCATION
                    | USN_REASON_BASIC_INFO_CHANGE
                    | USN_REASON_CLOSE)
                != 0
        {
            node.modified_unix_ms = Some(timestamp_unix_ms);
        }
        if event.reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME) != 0 {
            if let Some(link) = node
                .links
                .iter_mut()
                .find(|link| link.parent_frn == event.parent_frn && link.name == event.name)
            {
                link.is_deleted = false;
            } else {
                node.links.push(IndexedFileLink {
                    parent_frn: event.parent_frn,
                    name: event.name.clone(),
                    is_deleted: false,
                });
            }
        }
        if event.reason & USN_REASON_FILE_DELETE != 0 {
            for link in &mut node.links {
                link.is_deleted = true;
            }
            if !node
                .links
                .iter()
                .any(|link| link.parent_frn == event.parent_frn && link.name == event.name)
            {
                node.links.push(IndexedFileLink {
                    parent_frn: event.parent_frn,
                    name: event.name.clone(),
                    is_deleted: true,
                });
            }
        } else if event.reason & USN_REASON_RENAME_OLD_NAME != 0
            && event.reason & USN_REASON_RENAME_NEW_NAME == 0
        {
            if let Some(link) = node
                .links
                .iter_mut()
                .find(|link| link.parent_frn == event.parent_frn && link.name == event.name)
            {
                link.is_deleted = true;
            } else {
                node.links.push(IndexedFileLink {
                    parent_frn: event.parent_frn,
                    name: event.name.clone(),
                    is_deleted: true,
                });
            }
        }
        self.reconcile_record(event.frn, node)
    }

    /// Replace a record's live links while retaining removed names as historical deletions.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid links or replacement of the root with a non-directory.
    pub fn reconcile_record(
        &mut self,
        frn: u64,
        mut record: IndexedFileRecord,
    ) -> eyre::Result<()> {
        record.validate()?;
        eyre::ensure!(
            frn != self.root_frn || record.is_directory,
            "Indexed root must remain a directory"
        );
        if let Some(old) = self.nodes.get(&frn) {
            for link in &old.links {
                if !record.links.iter().any(|updated| {
                    updated.parent_frn == link.parent_frn && updated.name == link.name
                }) {
                    record.links.push(IndexedFileLink {
                        parent_frn: link.parent_frn,
                        name: link.name.clone(),
                        is_deleted: true,
                    });
                }
            }
        }
        record.links.sort_by(|left, right| {
            left.parent_frn
                .cmp(&right.parent_frn)
                .then_with(|| left.name.cmp(&right.name))
        });
        // Old edges remain as deleted history; only newly observed names need new memberships.
        for link in &record.links {
            self.reverse_children
                .entry(link.parent_frn)
                .or_default()
                .entry(link.name.clone())
                .or_default()
                .insert(frn);
        }
        self.nodes.insert(frn, record);
        Ok(())
    }

    /// Update metadata on an already-tracked record without altering its topology links.
    /// Returns `true` when the record exists and at least one metadata field changed.
    pub fn update_record_metadata(
        &mut self,
        frn: u64,
        modified_unix_ms: Option<i64>,
        size_bytes: Option<Option<u64>>,
    ) -> bool {
        let Some(node) = self.nodes.get_mut(&frn) else {
            return false;
        };
        let mut changed = false;
        if let Some(modified_unix_ms) = modified_unix_ms
            && node.modified_unix_ms != Some(modified_unix_ms)
        {
            node.modified_unix_ms = Some(modified_unix_ms);
            changed = true;
        }
        if let Some(new_size) = size_bytes {
            let effective_size = if node.is_directory { None } else { new_size };
            if node.size_bytes != effective_size {
                node.size_bytes = effective_size;
                changed = true;
            }
        }
        changed
    }

    /// Restore the exact records saved before a failed incremental batch.
    ///
    /// Unlike reconciliation, rollback removes newly introduced names and records.
    pub fn restore_records(&mut self, records: FxHashMap<u64, Option<IndexedFileRecord>>) {
        for (frn, previous) in records {
            if let Some(current) = self.nodes.remove(&frn) {
                for link in current.links {
                    if let Some(names) = self.reverse_children.get_mut(&link.parent_frn) {
                        if let Some(children) = names.get_mut(&link.name) {
                            children.remove(&frn);
                            if children.is_empty() {
                                names.remove(&link.name);
                            }
                        }
                        if names.is_empty() {
                            self.reverse_children.remove(&link.parent_frn);
                        }
                    }
                }
            }
            if let Some(previous) = previous {
                for link in &previous.links {
                    self.reverse_children
                        .entry(link.parent_frn)
                        .or_default()
                        .entry(link.name.clone())
                        .or_default()
                        .insert(frn);
                }
                self.nodes.insert(frn, previous);
            }
        }
    }

    /// # Errors
    ///
    /// Returns an error if cancellation is requested while projecting the complete graph.
    pub fn project_rows(
        &self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<SearchIndexPathRow>> {
        self.project_rows_with_progress(cancel, |_, _| {})
    }

    /// Project the complete identity graph into search-index path rows while reporting progress.
    ///
    /// # Errors
    ///
    /// Returns an error if cancellation is requested while projecting the complete graph.
    pub fn project_rows_with_progress(
        &self,
        cancel: &CancellationScope,
        on_progress: impl FnMut(u64, u64),
    ) -> eyre::Result<Vec<SearchIndexPathRow>> {
        self.projected_rows_with_progress(cancel, on_progress)
            .map(|rows| {
                rows.into_iter()
                    .map(|projected| SearchIndexPathRow {
                        path: projected.path,
                        has_deleted_entries: !projected.is_live,
                        frn: Some(projected.frn),
                        modified_unix_ms: projected.modified_unix_ms,
                        size_bytes: projected.size_bytes,
                    })
                    .collect()
            })
    }

    /// # Errors
    ///
    /// Returns an error if cancellation is requested while projecting records.
    pub fn projected_rows(
        &self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<ProjectedIndexPath>> {
        self.projected_rows_with_progress(cancel, |_, _| {})
    }

    /// # Errors
    ///
    /// Returns an error if cancellation is requested while projecting records.
    pub fn projected_rows_with_progress(
        &self,
        cancel: &CancellationScope,
        mut on_progress: impl FnMut(u64, u64),
    ) -> eyre::Result<Vec<ProjectedIndexPath>> {
        let mut memo = FxHashMap::<u64, Vec<ProjectedIndexPath>>::default();
        let mut visiting = FxHashSet::<u64>::default();
        let mut path_states = BTreeMap::<Pathlike, ProjectedIndexPath>::new();
        let total = u64::try_from(self.nodes.len()).unwrap_or(u64::MAX);
        on_progress(0, total);
        let mut last_report = Instant::now();
        for (index, frn) in self.nodes.keys().copied().enumerate() {
            cancel.bail_if_cancelled()?;
            for projected in self.projected_paths_for(frn, &mut memo, &mut visiting) {
                cancel.bail_if_cancelled()?;
                path_states
                    .entry(projected.path.clone())
                    .and_modify(|existing| {
                        let incoming_wins =
                            (projected.is_live, projected.frn) > (existing.is_live, existing.frn);
                        if incoming_wins {
                            *existing = projected.clone();
                        }
                    })
                    .or_insert(projected);
            }
            if index.is_multiple_of(4_096) {
                let now = Instant::now();
                if now.duration_since(last_report) >= Duration::from_millis(60) {
                    last_report = now;
                    on_progress(u64::try_from(index + 1).unwrap_or(total), total);
                }
            }
        }
        on_progress(total, total);
        Ok(path_states.into_values().collect())
    }

    /// Resolve a record through its parent links, reusing paths within one graph version.
    /// The caller must discard `memo` after mutating the graph. `visiting` tracks
    /// the active traversal and prevents historical link cycles from recursing forever.
    #[must_use]
    pub fn projected_paths_for(
        &self,
        frn: u64,
        memo: &mut FxHashMap<u64, Vec<ProjectedIndexPath>>,
        visiting: &mut FxHashSet<u64>,
    ) -> Vec<ProjectedIndexPath> {
        if let Some(cached) = memo.get(&frn) {
            return cached.clone();
        }
        if !visiting.insert(frn) {
            warn!(drive = %self.drive_letter, frn, "Detected cycle while projecting indexed graph");
            return Vec::new();
        }
        let projected = if frn == self.root_frn {
            let root_node = self.nodes.get(&frn);
            vec![ProjectedIndexPath {
                path: format!("{}:\\", self.drive_letter).into(),
                is_live: true,
                frn,
                modified_unix_ms: root_node.and_then(|node| node.modified_unix_ms),
                size_bytes: None,
            }]
        } else {
            let Some(node) = self.nodes.get(&frn) else {
                visiting.remove(&frn);
                return Vec::new();
            };
            let size_bytes = if node.is_directory {
                None
            } else {
                node.size_bytes
            };
            let mut by_path = BTreeMap::<Pathlike, bool>::new();
            for link in &node.links {
                for parent in self.projected_paths_for(link.parent_frn, memo, visiting) {
                    let path = Pathlike::from(format!(
                        "{}\\{}",
                        parent.path.as_str().trim_end_matches('\\'),
                        link.name
                    ));
                    let is_live = parent.is_live && !link.is_deleted;
                    by_path
                        .entry(path)
                        .and_modify(|existing| *existing |= is_live)
                        .or_insert(is_live);
                }
            }
            by_path
                .into_iter()
                .map(|(path, is_live)| ProjectedIndexPath {
                    path,
                    is_live,
                    frn,
                    modified_unix_ms: node.modified_unix_ms,
                    size_bytes,
                })
                .collect()
        };
        visiting.remove(&frn);
        memo.insert(frn, projected.clone());
        projected
    }
}

#[cfg(test)]
mod tests;
