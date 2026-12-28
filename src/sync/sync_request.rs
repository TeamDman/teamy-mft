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
use crate::sync::AdaptiveSyncScheduler;
use crate::sync::IfExistsOutputBehaviour;
use crate::sync::SyncDecision;
use crate::sync::SyncDiskSpacePreflight;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncIndex;
use crate::sync::SyncMft;
use crate::sync::SyncPlannedDrive;
use crate::sync::SyncProgressReporter;
use crate::sync::SyncResult;
use crate::ui::format_bytes;
use crate::windows_utils::elevation::ensure_elevated;
use crate::windows_utils::system::SystemCpuSampler;
use crate::windows_utils::system::SystemMemoryStatus;
use crate::windows_utils::system::current_process_working_set_bytes;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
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
        self.execute_with_progress(&SyncProgressReporter::noop(), false, cancel)
            .await
    }

    /// Synchronize snapshots, indexes, and publication sidecars while streaming structured
    /// per-drive progress and adaptive RAM-budget scheduling metrics to `progress`.
    ///
    /// # Errors
    ///
    /// Returns an error if elevation, cache access, preflight, acquisition,
    /// indexing or sidecar publication fails.
    #[expect(
        clippy::too_many_lines,
        reason = "keeps preflight, adaptive RAM budgeting, cursor capture, drive execution, and sidecar publication in one visible workflow"
    )]
    pub async fn execute_with_progress(
        self,
        progress: &SyncProgressReporter,
        has_post_sync_usn_replay: bool,
        cancel: &CancellationScope,
    ) -> eyre::Result<SyncResult> {
        cancel.bail_if_cancelled()?;
        ensure_elevated(self.console_pid)?;
        crate::machine::security::verify_no_reparse_point_in_path(&self.sync_dir)?;
        std::fs::create_dir_all(&self.sync_dir)?;
        crate::machine::security::verify_no_reparse_point_in_path(&self.sync_dir)?;
        let _directory_guard = DirectoryExclusivityGuard::acquire(&self.sync_dir)?;
        let drives = self.prepare()?;
        let pool = self.build_index_pool()?;
        let cpu_threads = pool.current_num_threads().max(1);
        let has_active_drives = drives
            .values()
            .any(|(_, decision)| *decision != SyncDecision::Skip);

        let initial_memory = SystemMemoryStatus::query().ok();
        let baseline_process_bytes = current_process_working_set_bytes().unwrap_or(0);
        let initial_ram_budget = initial_memory.map_or(0, |memory| {
            AdaptiveSyncScheduler::live_ram_budget_bytes(
                memory,
                baseline_process_bytes,
                baseline_process_bytes,
            )
        });

        let mut estimated_mft_by_drive = FxHashMap::<DriveLetter, Option<u64>>::default();
        let effective_parallel = if has_active_drives {
            cancel.bail_if_cancelled()?;
            let mut preflight = SyncDiskSpacePreflight::collect(&self.sync_dir, &drives, 1)?;
            for planned in &preflight.drives {
                estimated_mft_by_drive.insert(planned.drive_letter, planned.estimated_mft_bytes);
            }
            let active_mft_sizes = preflight
                .drives
                .iter()
                .filter(|drive| drive.decision != SyncDecision::Skip)
                .map(|drive| drive.estimated_mft_bytes)
                .collect::<Vec<_>>();
            let chosen_parallel = match self.parallel {
                ParallelismLimit::Fixed(limit) => limit.get(),
                ParallelismLimit::Automatic => {
                    let ram_cap = AdaptiveSyncScheduler::max_initial_concurrency(
                        ParallelismLimit::Automatic,
                        cpu_threads,
                        &active_mft_sizes,
                        initial_ram_budget,
                    );
                    let mut chosen = 1usize;
                    for candidate in (1..=ram_cap).rev() {
                        preflight.parallel = candidate;
                        if preflight.evaluate().has_sufficient_space() {
                            chosen = candidate;
                            break;
                        }
                    }
                    chosen
                }
            };
            preflight.parallel = chosen_parallel;
            let report = preflight.verify()?;
            tracing::info!(
                sync_dir = %self.sync_dir.display(),
                available_bytes = report.available_bytes,
                required_peak_bytes = report.required_peak_bytes,
                peak_mft_staging_bytes = report.peak_mft_staging_bytes,
                peak_index_staging_bytes = report.peak_index_staging_bytes,
                net_mft_growth_bytes = report.net_mft_growth_bytes,
                parallel = report.effective_parallel,
                policy = ?self.parallel,
                initial_ram_budget_bytes = initial_ram_budget,
                "Disk-space and RAM-budget preflight passed"
            );
            report.effective_parallel
        } else {
            1
        };

        let planned_drives = drives
            .iter()
            .map(|(&drive_letter, (_, decision))| {
                let estimated_mft = estimated_mft_by_drive.get(&drive_letter).copied().flatten();
                let skipped = *decision == SyncDecision::Skip;
                SyncPlannedDrive {
                    drive_letter,
                    estimated_mft_bytes: estimated_mft.unwrap_or(0),
                    estimated_index_ram_bytes: if skipped {
                        0
                    } else {
                        AdaptiveSyncScheduler::estimated_index_ram_bytes(estimated_mft)
                    },
                    skipped,
                }
            })
            .collect::<Vec<_>>();
        let parallelism_label = match self.parallel {
            ParallelismLimit::Automatic => format!("adaptive (max {effective_parallel})"),
            ParallelismLimit::Fixed(limit) => format!("fixed ({limit})"),
        };
        let reported_ram_budget = match self.parallel {
            ParallelismLimit::Automatic => initial_ram_budget,
            ParallelismLimit::Fixed(_) => 0,
        };
        progress.emit_plan(planned_drives, parallelism_label, reported_ram_budget);

        let mut live_drives = Vec::new();
        let mut snapshot_cursors = FxHashMap::default();
        let mut skipped_drives = Vec::new();
        // Capture cursors before acquisition so live refresh can replay changes made during it.
        for (&drive, (info, decision)) in &drives {
            cancel.bail_if_cancelled()?;
            if *decision == SyncDecision::Skip {
                skipped_drives.push((drive, String::from("Existing base index retained")));
                progress.emit_phase(drive, SyncDrivePhase::Skipped, None);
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

        let scheduler = AdaptiveSyncScheduler::new(
            self.parallel,
            effective_parallel,
            baseline_process_bytes,
            estimated_mft_by_drive,
        );
        self.execute_drives_with_scheduler(
            &drives,
            &snapshot_cursors,
            pool,
            scheduler,
            progress,
            cancel,
        )
        .await?;
        let live_set: FxHashSet<DriveLetter> = live_drives.iter().copied().collect();
        Self::publish_sidecars_with_progress(
            &drives,
            &live_set,
            has_post_sync_usn_replay,
            progress,
        )?;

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

    #[cfg(test)]
    fn publish_sidecars(
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
    ) -> eyre::Result<()> {
        Self::publish_sidecars_with_progress(
            drives,
            &FxHashSet::default(),
            false,
            &SyncProgressReporter::noop(),
        )
    }

    fn publish_sidecars_with_progress(
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
        live_drives: &FxHashSet<DriveLetter>,
        has_post_sync_usn_replay: bool,
        progress: &SyncProgressReporter,
    ) -> eyre::Result<()> {
        for (info, decision) in drives.values() {
            if *decision == SyncDecision::Skip {
                continue;
            }
            let drive = info.drive_letter;
            progress.emit_phase(drive, SyncDrivePhase::PublishingSidecars, None);
            let base = MappedSearchIndex::open(&info.base_index_path)?;
            let bytes = SearchIndexBytes::new(base.bytes());
            let Some(IndexStateIdentity::Base(generation)) = bytes.state_identity()? else {
                eyre::bail!(
                    "Cannot publish sidecars without persisted base state for drive {}",
                    drive
                );
            };
            let cursor = bytes.journal_cursor()?;
            drop(base);
            SearchIndexBytesMut::from_rows(
                SearchIndexHeader::new(drive, Information::new::<byte>(0), 0),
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
                    drive_letter: drive,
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
                    ..PublishedCheckpoint::empty(drive, SEARCH_INDEX_VERSION)
                }
            };
            save_checkpoint(&info.checkpoint_path, &checkpoint)?;
            if has_post_sync_usn_replay && live_drives.contains(&drive) {
                progress.emit_phase(
                    drive,
                    SyncDrivePhase::ReplayingUsn,
                    Some(String::from("waiting for USN catch-up")),
                );
            } else {
                progress.emit_phase(drive, SyncDrivePhase::Completed, None);
            }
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
        let parallel = pool.current_num_threads().max(1);
        let scheduler = AdaptiveSyncScheduler::new(
            self.parallel,
            parallel,
            0,
            drives.iter().map(|(&drive, (info, _))| {
                (
                    drive,
                    std::fs::metadata(&info.mft_path).ok().map(|m| m.len()),
                )
            }),
        );
        self.execute_drives_with_scheduler(
            drives,
            snapshot_cursors,
            pool,
            scheduler,
            &SyncProgressReporter::noop(),
            cancel,
        )
        .await
    }

    /// # Errors
    ///
    /// Returns acquisition, indexing or worker errors after draining all work.
    async fn execute_drives_with_scheduler(
        &self,
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
        snapshot_cursors: &FxHashMap<DriveLetter, IndexedJournalCursor>,
        pool: Arc<rayon::ThreadPool>,
        scheduler: AdaptiveSyncScheduler,
        progress: &SyncProgressReporter,
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        let mft_already_exists = drives
            .values()
            .filter(|(_, decision)| *decision == SyncDecision::Index)
            .map(|(info, _)| Ok(info.clone()))
            .collect::<Vec<_>>();
        let mft_to_stream = drives
            .values()
            .filter_map(|(info, decision)| {
                (*decision == SyncDecision::MftAndIndex).then_some(info.clone())
            })
            .collect::<Vec<_>>();
        let max_concurrency = scheduler.max_concurrency();
        tracing::info!(
            max_concurrency,
            policy = ?self.parallel,
            rayon_threads = pool.current_num_threads(),
            "Syncing drives with bounded streaming reads and RAM-aware indexing"
        );
        let snapshots = SyncMft::invoke_with_progress(
            mft_to_stream.iter(),
            max_concurrency,
            self.console_pid,
            progress.clone(),
            cancel.clone(),
        )?;
        let ready = futures::stream::select(snapshots, futures::stream::iter(mft_already_exists));
        let cancel = cancel.clone();
        let snapshot_cursors = snapshot_cursors.clone();
        let build_progress = progress.clone();
        Self::build_ready_indexes_scheduled(ready, pool, scheduler, progress, move |info| {
            cancel.bail_if_cancelled()?;
            let result = SyncIndex::build(
                &info,
                snapshot_cursors.get(&info.drive_letter).copied(),
                &build_progress,
                &cancel,
            );
            if let Err(error) = &result {
                build_progress.emit_phase(
                    info.drive_letter,
                    SyncDrivePhase::Failed,
                    Some(error.to_string()),
                );
            }
            result
        })
        .await
    }

    #[cfg(test)]
    async fn build_ready_indexes<S, F>(
        ready: S,
        pool: Arc<rayon::ThreadPool>,
        build: F,
    ) -> eyre::Result<()>
    where
        S: futures::Stream<Item = eyre::Result<DriveArtifactInfo>>,
        F: Fn(DriveArtifactInfo) -> eyre::Result<()> + Send + Sync + 'static,
    {
        let parallel = pool.current_num_threads().max(1);
        let scheduler = AdaptiveSyncScheduler::new(parallel.into(), parallel, 0, []);
        Self::build_ready_indexes_scheduled(
            ready,
            pool,
            scheduler,
            &SyncProgressReporter::noop(),
            build,
        )
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "scheduler loop coordinates streaming snapshot arrival, RAM-budgeted admission, metrics updates, and complete worker draining on error"
    )]
    async fn build_ready_indexes_scheduled<S, F>(
        ready: S,
        pool: Arc<rayon::ThreadPool>,
        mut scheduler: AdaptiveSyncScheduler,
        progress: &SyncProgressReporter,
        build: F,
    ) -> eyre::Result<()>
    where
        S: futures::Stream<Item = eyre::Result<DriveArtifactInfo>>,
        F: Fn(DriveArtifactInfo) -> eyre::Result<()> + Send + Sync + 'static,
    {
        let build = Arc::new(build);
        let mut ready_stream = pin!(ready.fuse());
        let mut stream_done = false;
        let mut pending_ready: Vec<DriveArtifactInfo> = Vec::new();
        let mut waiting_notified: FxHashSet<DriveLetter> = FxHashSet::default();
        let mut in_flight: FuturesUnordered<
            tokio::task::JoinHandle<(DriveLetter, eyre::Result<()>)>,
        > = FuturesUnordered::new();
        let mut first_error: Option<eyre::Report> = None;
        let mut cpu_sampler = SystemCpuSampler::new();
        let mut metrics_tick = tokio::time::interval(Duration::from_millis(350));
        metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            // Admit as many ready snapshots as concurrency and live RAM headroom permit.
            if first_error.is_none() && !pending_ready.is_empty() {
                let memory = SystemMemoryStatus::query().unwrap_or(SystemMemoryStatus {
                    total_physical_bytes: 0,
                    available_physical_bytes: 0,
                });
                let current_process = current_process_working_set_bytes().unwrap_or(0);
                while !pending_ready.is_empty() {
                    let pending_letters = pending_ready
                        .iter()
                        .map(|info| info.drive_letter)
                        .collect::<Vec<_>>();
                    let Some(chosen_idx) = scheduler.select_next_ready_index(
                        &pending_letters,
                        memory,
                        current_process,
                    ) else {
                        break;
                    };
                    let info = pending_ready.remove(chosen_idx);
                    let drive = info.drive_letter;
                    waiting_notified.remove(&drive);
                    scheduler.reserve(drive);
                    let build = Arc::clone(&build);
                    let pool = Arc::clone(&pool);
                    let parent = Span::current();
                    let dispatch = tracing::dispatcher::get_default(Clone::clone);
                    in_flight.push(tokio::task::spawn_blocking(move || {
                        let result = pool.install(|| {
                            // Rayon runs on another thread; enter the RPC context there.
                            tracing::dispatcher::with_default(&dispatch, || {
                                let _parent = parent.enter();
                                let _span = info_span!(
                                    "build_cached_search_index_for_drive",
                                    drive = %drive,
                                )
                                .entered();
                                build(info)
                            })
                        });
                        (drive, result)
                    }));
                }

                // Inform the UI when ready snapshots are waiting on RAM budget headroom.
                if scheduler.policy() == ParallelismLimit::Automatic {
                    for info in &pending_ready {
                        if waiting_notified.insert(info.drive_letter) {
                            let est = scheduler.estimated_ram_for(info.drive_letter);
                            progress.emit_phase(
                                info.drive_letter,
                                SyncDrivePhase::Queued,
                                Some(format!("waiting for RAM ~{}", format_bytes(est))),
                            );
                        }
                    }
                }
            }

            emit_scheduler_metrics(progress, &scheduler, &mut cpu_sampler);

            if stream_done
                && in_flight.is_empty()
                && (pending_ready.is_empty() || first_error.is_some())
            {
                break;
            }

            let wait_for_ram = first_error.is_none() && !pending_ready.is_empty();
            tokio::select! {
                maybe_item = ready_stream.next(), if !stream_done => {
                    match maybe_item {
                        Some(Ok(info)) => {
                            if first_error.is_none() {
                                pending_ready.push(info);
                            }
                        }
                        Some(Err(error)) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                            pending_ready.clear();
                        }
                        None => {
                            stream_done = true;
                        }
                    }
                }
                Some(joined) = in_flight.next(), if !in_flight.is_empty() => {
                    match joined {
                        Ok((drive, Ok(()))) => {
                            scheduler.release(drive);
                        }
                        Ok((drive, Err(error))) => {
                            scheduler.release(drive);
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                            pending_ready.clear();
                        }
                        Err(join_error) => {
                            if first_error.is_none() {
                                first_error = Some(eyre::eyre!("Failed joining index task: {join_error}"));
                            }
                            pending_ready.clear();
                        }
                    }
                }
                _ = metrics_tick.tick(), if wait_for_ram || !in_flight.is_empty() => {
                    // Periodic wakeup updates live RAM/CPU telemetry and retries admission if RAM freed up.
                }
            }
        }

        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "CPU tenths percentage is clamped to 0..=1000 and fits comfortably in u16"
)]
fn emit_scheduler_metrics(
    progress: &SyncProgressReporter,
    scheduler: &AdaptiveSyncScheduler,
    cpu_sampler: &mut SystemCpuSampler,
) {
    if !progress.is_active() {
        return;
    }
    let Ok(memory) = SystemMemoryStatus::query() else {
        return;
    };
    let cpu_tenths = cpu_sampler
        .sample_percent()
        .map(|pct| (pct * 10.0).round().clamp(0.0, 1000.0) as u16);
    progress.emit_system_metrics(
        memory.used_physical_bytes(),
        memory.total_physical_bytes,
        memory.available_physical_bytes,
        cpu_tenths,
        u32::try_from(scheduler.in_flight_count()).unwrap_or(u32::MAX),
        scheduler.reserved_bytes(),
    );
}

#[cfg(test)]
mod tests;
