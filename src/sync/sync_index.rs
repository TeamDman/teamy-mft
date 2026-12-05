use crate::machine::DriveArtifactInfo;
use crate::mft::mft_file::MftFile;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::SearchIndexHeader;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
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
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        if !info.mft_path.is_file() {
            bail!(
                "Cannot build index for drive {}: missing {}",
                info.drive_letter,
                info.mft_path.display()
            );
        }

        let start = Instant::now();
        info!(drive_letter = %info.drive_letter, mft_path = %info.mft_path.display(), "Building search index from cached snapshot");
        let mft_file = {
            let _span = info_span!(
                "load_cached_mft_for_index",
                drive = %info.drive_letter,
                mft_path = %info.mft_path.display(),
            )
            .entered();
            MftFile::from_path(&info.mft_path, cancel).wrap_err_with(|| {
                format!(
                    "Failed parsing MFT snapshot for drive {} from {}",
                    info.drive_letter,
                    info.mft_path.display()
                )
            })?
        };

        let mft_size = mft_file.size();
        let graph = IndexedDriveGraph::from_mft_with_cancel(info.drive_letter, &mft_file, cancel)
            .wrap_err_with(|| {
            format!(
                "Failed processing MFT data for drive {} from {}",
                info.drive_letter,
                info.mft_path.display()
            )
        })?;

        let rows = graph.project_rows(cancel)?;
        drop(mft_file);
        cancel.bail_if_cancelled()?;
        SearchIndexBytesMut::from_owned_rows(
            SearchIndexHeader::new(info.drive_letter, mft_size, u64::try_from(rows.len())?),
            rows,
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation: Uuid::new_v4(),
            journal,
            graph,
        }))
        .write_to_path_with_cancel(&info.base_index_path, cancel)
        .wrap_err_with(|| {
            format!(
                "Failed writing index output for drive {} to {}",
                info.drive_letter,
                info.base_index_path.display()
            )
        })?;
        info!(drive_letter = %info.drive_letter, elapsed_ms = start.elapsed().as_millis(), "Cached search index build finished");
        Ok(())
    }
}
