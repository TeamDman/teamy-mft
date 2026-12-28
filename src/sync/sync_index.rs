use crate::machine::DriveArtifactInfo;
use crate::mft::mft_file::MftFile;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::SearchIndexHeader;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncProgressReporter;
use eyre::Context;
use eyre::bail;
use std::time::Instant;
use teamy_cancellation::CancellationScope;
use tracing::info;
use tracing::info_span;
use uuid::Uuid;

#[derive(Debug)]
pub(super) struct SyncIndex;

impl SyncIndex {
    pub(super) fn build(
        info: &DriveArtifactInfo,
        journal: Option<IndexedJournalCursor>,
        progress: &SyncProgressReporter,
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        if !info.mft_path.is_file() {
            bail!(
                "Cannot build index for drive {}: missing {}",
                info.drive_letter,
                info.mft_path.display()
            );
        }

        let drive = info.drive_letter;
        let start = Instant::now();
        info!(drive_letter = %drive, mft_path = %info.mft_path.display(), "Building search index from cached snapshot");
        let mft_file = {
            let _span = info_span!(
                "load_cached_mft_for_index",
                drive = %drive,
                mft_path = %info.mft_path.display(),
            )
            .entered();
            MftFile::from_path_with_progress(
                &info.mft_path,
                cancel,
                |done, total| {
                    progress.emit_progress(
                        drive,
                        SyncDrivePhase::LoadingMft,
                        done,
                        total,
                        "bytes",
                        None,
                    );
                },
                |done, total| {
                    progress.emit_progress(
                        drive,
                        SyncDrivePhase::ApplyingFixups,
                        done,
                        total,
                        "records",
                        None,
                    );
                },
            )
            .wrap_err_with(|| {
                format!(
                    "Failed parsing MFT snapshot for drive {} from {}",
                    drive,
                    info.mft_path.display()
                )
            })?
        };

        let mft_size = mft_file.size();
        let graph =
            IndexedDriveGraph::from_mft_with_progress(drive, &mft_file, cancel, |done, total| {
                progress.emit_progress(
                    drive,
                    SyncDrivePhase::CollectingRecords,
                    done,
                    total,
                    "records",
                    None,
                );
            })
            .wrap_err_with(|| {
                format!(
                    "Failed processing MFT data for drive {} from {}",
                    drive,
                    info.mft_path.display()
                )
            })?;

        let rows = graph.project_rows_with_progress(cancel, |done, total| {
            progress.emit_progress(
                drive,
                SyncDrivePhase::ResolvingPaths,
                done,
                total,
                "records",
                None,
            );
        })?;
        drop(mft_file);
        cancel.bail_if_cancelled()?;
        SearchIndexBytesMut::from_owned_rows(
            SearchIndexHeader::new(drive, mft_size, u64::try_from(rows.len())?),
            rows,
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation: Uuid::new_v4(),
            journal,
            graph,
        }))
        .write_to_path_with_progress(&info.base_index_path, cancel, progress)
        .wrap_err_with(|| {
            format!(
                "Failed writing index output for drive {} to {}",
                drive,
                info.base_index_path.display()
            )
        })?;
        info!(drive_letter = %drive, elapsed_ms = start.elapsed().as_millis(), "Cached search index build finished");
        Ok(())
    }
}
