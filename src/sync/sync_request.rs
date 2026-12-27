use crate::domain::DirectoryExclusivityGuard;
use crate::domain::DriveLetter;
use crate::domain::ParallelismLimit;
use crate::machine::DriveArtifactInfo;
use crate::machine::DriveArtifactInfoCollection;
use crate::machine::config::PublishedCheckpoint;
use crate::machine::config::current_unix_ms;
use crate::machine::config::load_checkpoint;
use crate::machine::config::save_checkpoint;
use crate::machine::usn::VolumeUsnJournalHandle;
use crate::search_index::IndexState;
use crate::search_index::IndexStateIdentity;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::MappedSearchIndex;
use crate::search_index::SearchIndexHeader;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::sync::IfExistsOutputBehaviour;
use crate::sync::SyncDecision;
use crate::sync::SyncDiskSpacePreflight;
use crate::sync::SyncIndex;
use crate::sync::SyncMft;
use crate::sync::SyncResult;
use crate::windows_utils::elevation::ensure_elevated;
use futures::StreamExt;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use teamy_cancellation::CancellationScope;
use tracing::Span;
use tracing::debug;
use tracing::info_span;
use tracing::warn;
use uom::si::information::byte;
use uom::si::usize::Information;

#[derive(Debug, Clone)]
pub struct SyncRequest {
    pub sync_dir: PathBuf,
    pub drive_letters: Vec<DriveLetter>,
    pub if_exists: IfExistsOutputBehaviour,
    pub parallel: ParallelismLimit,
    pub console_pid: Option<u32>,
}

impl SyncRequest {
    /// Synchronize snapshots, indexes and their publication sidecars.
    ///
    /// # Errors
    ///
    /// Returns an error if elevation, cache access, preflight, acquisition,
    /// indexing or sidecar publication fails.
    pub async fn execute(self, cancel: &CancellationScope) -> eyre::Result<SyncResult> {
        cancel.bail_if_cancelled()?;
        ensure_elevated(self.console_pid)?;
        crate::machine::security::verify_no_reparse_point_in_path(&self.sync_dir)?;
        std::fs::create_dir_all(&self.sync_dir)?;
        crate::machine::security::verify_no_reparse_point_in_path(&self.sync_dir)?;
        let _directory_guard = DirectoryExclusivityGuard::acquire(&self.sync_dir)?;
        let drives = self.prepare()?;
        let pool = self.build_index_pool()?;
        let parallel = pool.current_num_threads().max(1);
        if drives
            .values()
            .any(|(_, decision)| *decision != SyncDecision::Skip)
        {
            cancel.bail_if_cancelled()?;
            let report =
                SyncDiskSpacePreflight::collect(&self.sync_dir, &drives, parallel)?.verify()?;
            tracing::info!(
                sync_dir = %self.sync_dir.display(),
                available_bytes = report.available_bytes,
                required_peak_bytes = report.required_peak_bytes,
                peak_mft_staging_bytes = report.peak_mft_staging_bytes,
                peak_index_staging_bytes = report.peak_index_staging_bytes,
                net_mft_growth_bytes = report.net_mft_growth_bytes,
                parallel = report.effective_parallel,
                "Disk-space preflight passed"
            );
        }
        let mut live_drives = Vec::new();
        let mut snapshot_cursors = FxHashMap::default();
        let mut skipped_drives = Vec::new();
        // Capture cursors before acquisition so live refresh can replay changes made during it.
        for (&drive, (info, decision)) in &drives {
            cancel.bail_if_cancelled()?;
            if *decision == SyncDecision::Skip {
                skipped_drives.push((drive, String::from("Existing base index retained")));
                continue;
            }
            let journal = if *decision == SyncDecision::Index {
                load_checkpoint(&info.checkpoint_path)?
                    .and_then(|checkpoint| {
                        if checkpoint.drive_letter != drive {
                            return None;
                        }
                        Some(IndexedJournalCursor {
                            volume_serial_number: checkpoint.volume_serial_number?,
                            journal_id: checkpoint.journal_id?,
                            next_usn: checkpoint.snapshot_usn?,
                        })
                    })
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "Cached snapshot has no complete journal identity and starting cursor"
                        )
                    })
            } else {
                VolumeUsnJournalHandle::open(drive).and_then(|journal| {
                    let volume_serial_number = journal.volume_serial_number()?;
                    let cursor = journal.query_cursor()?;
                    Ok(IndexedJournalCursor {
                        volume_serial_number,
                        journal_id: cursor.journal_id,
                        next_usn: cursor.next_usn,
                    })
                })
            };
            match journal {
                Ok(cursor) => {
                    live_drives.push(drive);
                    snapshot_cursors.insert(drive, cursor);
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    warn!(
                        drive = %drive,
                        error = %message,
                        "USN journal unavailable; syncing snapshot without live updates"
                    );
                    skipped_drives.push((drive, message));
                }
            }
        }
        self.execute_drives_with_pool(&drives, &snapshot_cursors, pool, cancel)
            .await?;
        Self::publish_sidecars(&drives)?;

        Ok(SyncResult {
            synced_drives: drives
                .iter()
                .filter_map(|(&drive, (_, decision))| {
                    (*decision != SyncDecision::Skip).then_some(drive)
                })
                .collect(),
            live_drives,
            skipped_drives,
        })
    }

    fn publish_sidecars(
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
    ) -> eyre::Result<()> {
        for (info, decision) in drives.values() {
            if *decision == SyncDecision::Skip {
                continue;
            }
            let base = MappedSearchIndex::open(&info.base_index_path)?;
            let bytes = SearchIndexBytes::new(base.bytes());
            let Some(IndexStateIdentity::Base(generation)) = bytes.state_identity()? else {
                eyre::bail!(
                    "Cannot publish sidecars without persisted base state for drive {}",
                    info.drive_letter
                );
            };
            let cursor = bytes.journal_cursor()?;
            drop(base);
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(info.drive_letter, Information::new::<byte>(0), 0),
                &[],
            )?
            .with_state(IndexState::Overlay(IndexedDriveDelta {
                base_generation: generation,
                journal: cursor,
                records: FxHashMap::default(),
            }))
            .write_to_path(&info.overlay_index_path)?;
            let checkpoint = if let Some(cursor) = cursor {
                PublishedCheckpoint {
                    drive_letter: info.drive_letter,
                    volume_serial_number: Some(cursor.volume_serial_number),
                    journal_id: Some(cursor.journal_id),
                    snapshot_usn: Some(cursor.next_usn),
                    last_usn: Some(cursor.next_usn),
                    published_at_unix_ms: current_unix_ms(),
                    overlay_row_count: 0,
                    base_index_version: SEARCH_INDEX_VERSION,
                }
            } else {
                PublishedCheckpoint {
                    published_at_unix_ms: current_unix_ms(),
                    ..PublishedCheckpoint::empty(info.drive_letter, SEARCH_INDEX_VERSION)
                }
            };
            save_checkpoint(&info.checkpoint_path, &checkpoint)?;
        }
        Ok(())
    }

    /// Select the MFT reads and index builds before any outputs are changed.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache directory cannot be created, no drives are
    /// requested, or `Abort` encounters an existing MFT or base index.
    fn prepare(&self) -> eyre::Result<BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>> {
        let drive_infos = DriveArtifactInfoCollection::resolve(
            &self.sync_dir,
            self.drive_letters.iter().copied(),
        )?;
        let mut drives = BTreeMap::new();
        for info in drive_infos {
            let decision = match self.if_exists {
                IfExistsOutputBehaviour::Abort => {
                    for path in [&info.base_index_path, &info.mft_path] {
                        eyre::ensure!(
                            !path.exists(),
                            "Aborting sync: {} already exists",
                            path.display()
                        );
                    }
                    SyncDecision::MftAndIndex
                }
                IfExistsOutputBehaviour::Skip if info.base_index_path.exists() => {
                    // Retain the matching snapshot and sidecars with the base index.
                    debug!(drive = %info.drive_letter, path = %info.base_index_path.display(), "Skipping existing index output");
                    SyncDecision::Skip
                }
                IfExistsOutputBehaviour::Skip if info.mft_path.exists() => {
                    debug!(drive = %info.drive_letter, path = %info.mft_path.display(), "Using existing MFT snapshot for indexing");
                    SyncDecision::Index
                }
                IfExistsOutputBehaviour::Overwrite | IfExistsOutputBehaviour::Skip => {
                    SyncDecision::MftAndIndex
                }
            };
            drives.insert(info.drive_letter, (info, decision));
        }
        Ok(drives)
    }

    fn build_index_pool(&self) -> eyre::Result<Arc<rayon::ThreadPool>> {
        // A private pool bounds Rayon scans, fixups and path resolution as well as drive jobs.
        // Never change the daemon's global Rayon pool or its live-query worker policy.
        let builder = rayon::ThreadPoolBuilder::new();
        Ok(Arc::new(
            match self.parallel {
                ParallelismLimit::Automatic => builder,
                ParallelismLimit::Fixed(limit) => builder.num_threads(limit.get()),
            }
            .build()?,
        ))
    }

    /// # Errors
    ///
    /// Returns acquisition, indexing or worker errors after draining all work.
    #[cfg(test)]
    async fn execute_drives(
        &self,
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
        snapshot_cursors: &FxHashMap<DriveLetter, IndexedJournalCursor>,
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        let pool = self.build_index_pool()?;
        self.execute_drives_with_pool(drives, snapshot_cursors, pool, cancel)
            .await
    }

    /// # Errors
    ///
    /// Returns acquisition, indexing or worker errors after draining all work.
    async fn execute_drives_with_pool(
        &self,
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
        snapshot_cursors: &FxHashMap<DriveLetter, IndexedJournalCursor>,
        pool: Arc<rayon::ThreadPool>,
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        let mft_already_exists = drives
            .values()
            .filter(|(_, decision)| *decision == SyncDecision::Index)
            .map(|(info, _)| Ok(info.clone()));
        // Resolve Rayon's automatic count before limiting concurrent MFT streaming and index builds.
        // Passing zero to for_each_concurrent would allow unlimited builds.
        let parallel = pool.current_num_threads().max(1);
        tracing::info!(
            parallel,
            "Syncing drives with bounded streaming reads and indexing"
        );
        let snapshots = SyncMft::invoke(
            drives.values().filter_map(|(info, decision)| {
                (*decision == SyncDecision::MftAndIndex).then_some(info)
            }),
            parallel,
            self.console_pid,
            cancel.clone(),
        )?;
        let ready = futures::stream::select(snapshots, futures::stream::iter(mft_already_exists));
        let cancel = cancel.clone();
        let snapshot_cursors = snapshot_cursors.clone();
        Self::build_ready_indexes(ready, pool, move |info| {
            cancel.bail_if_cancelled()?;
            SyncIndex::build(
                &info,
                snapshot_cursors.get(&info.drive_letter).copied(),
                &cancel,
            )
        })
        .await
    }

    async fn build_ready_indexes<S, F>(
        ready: S,
        pool: Arc<rayon::ThreadPool>,
        build: F,
    ) -> eyre::Result<()>
    where
        S: futures::Stream<Item = eyre::Result<DriveArtifactInfo>>,
        F: Fn(DriveArtifactInfo) -> eyre::Result<()> + Send + Sync + 'static,
    {
        let parallel = pool.current_num_threads();
        let build = Arc::new(build);
        let first_error = Arc::new(std::sync::Mutex::new(None));
        let error_for_jobs = Arc::clone(&first_error);
        // Drain acquisition and await every started task even after the first error.
        ready
            .for_each_concurrent(parallel, move |item| {
                let build = Arc::clone(&build);
                let pool = Arc::clone(&pool);
                let errors = Arc::clone(&error_for_jobs);
                async move {
                    let result = async {
                        let info = item?;
                        if errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_some()
                        {
                            return Ok(());
                        }
                        let parent = Span::current();
                        let dispatch = tracing::dispatcher::get_default(Clone::clone);
                        tokio::task::spawn_blocking(move || {
                            pool.install(|| {
                                // Rayon runs on another thread; enter the RPC context there.
                                tracing::dispatcher::with_default(&dispatch, || {
                                    let _parent = parent.enter();
                                    let _span = info_span!(
                                        "build_cached_search_index_for_drive",
                                        drive = %info.drive_letter,
                                    )
                                    .entered();
                                    build(info)
                                })
                            })
                        })
                        .await
                        .map_err(|error| eyre::eyre!("Failed joining index task: {error}"))?
                    }
                    .await;
                    if let Err(error) = result {
                        let mut first = errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if first.is_none() {
                            *first = Some(error);
                        }
                    }
                }
            })
            .await;
        match first_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
