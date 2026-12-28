use super::SearchIndexSerializationTables;
use super::StagedTempFileGuard;
use crate::search_index::IndexState;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncProgressReporter;
use eyre::Context;
use eyre::bail;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::info_span;

/// Buffer owned query rows and replay metadata for one atomic index publication.
#[derive(Debug, Clone)]
pub struct SearchIndexBytesMut {
    header: SearchIndexHeader,
    rows: Vec<SearchIndexPathRow>,
    state: Option<IndexState>,
}

impl SearchIndexBytesMut {
    #[must_use]
    pub fn new(header: SearchIndexHeader) -> Self {
        Self {
            header,
            rows: Vec::new(),
            state: None,
        }
    }

    /// # Errors
    ///
    /// Returns an error if the row cannot be buffered for later serialization.
    pub fn push_row(&mut self, row: &SearchIndexPathRow) -> eyre::Result<()> {
        self.rows.push(row.clone());
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if any row cannot be buffered for later serialization.
    pub fn extend_rows<'b>(
        &mut self,
        rows: impl IntoIterator<Item = &'b SearchIndexPathRow>,
    ) -> eyre::Result<()> {
        for row in rows {
            self.push_row(row)?;
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if the provided header version is unsupported or any row
    /// cannot be buffered for later serialization.
    pub fn from_rows(header: SearchIndexHeader, rows: &[SearchIndexPathRow]) -> eyre::Result<Self> {
        Self::from_owned_rows(header, rows.to_vec())
    }

    /// Accept already-owned rows without cloning every path into a second buffer.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported index version.
    pub fn from_owned_rows(
        header: SearchIndexHeader,
        rows: Vec<SearchIndexPathRow>,
    ) -> eyre::Result<Self> {
        if header.version != SEARCH_INDEX_VERSION {
            bail!(
                "Cannot build search index bytes with unsupported version {} (expected {})",
                header.version,
                SEARCH_INDEX_VERSION
            );
        }

        Ok(Self {
            header,
            rows,
            state: None,
        })
    }

    /// Publish replayable state in the same atomic file replacement as the query rows.
    #[must_use]
    pub fn with_state(mut self, state: IndexState) -> Self {
        self.state = Some(state);
        self
    }

    #[must_use]
    pub fn header(&self) -> SearchIndexHeader {
        self.header
    }

    /// # Errors
    ///
    /// Returns an error if the buffered rows cannot be serialized into the
    /// search-index byte format.
    pub fn into_inner(self) -> eyre::Result<Vec<u8>> {
        self.serialize(None, None)
    }

    pub(crate) fn into_inner_with_cancel(
        self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<u8>> {
        self.serialize(Some(cancel), None)
    }

    fn serialize(
        self,
        cancel: Option<&CancellationScope>,
        progress: Option<&SyncProgressReporter>,
    ) -> eyre::Result<Vec<u8>> {
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        eyre::ensure!(
            self.header.version == SEARCH_INDEX_VERSION,
            "Cannot build search index bytes with unsupported version {} (expected {SEARCH_INDEX_VERSION})",
            self.header.version
        );
        if let Some(IndexState::Base(snapshot)) = &self.state {
            eyre::ensure!(
                snapshot.graph.drive_letter == self.header.drive_letter,
                "Persisted graph drive does not match search index header"
            );
        }
        let drive = self.header.drive_letter;
        let state_bytes = self
            .state
            .as_ref()
            .map(|state| {
                state.encode_with_progress(cancel, &mut |done, total| {
                    if let Some(progress) = progress {
                        progress.emit_progress(
                            drive,
                            SyncDrivePhase::EncodingState,
                            done,
                            total,
                            "records",
                            None,
                        );
                    }
                })
            })
            .transpose()?
            .unwrap_or_default();
        let row_count = self.rows.len();
        let tables = {
            let _span = info_span!("collect_search_index_tables", row_count).entered();
            SearchIndexSerializationTables::collect_with_progress(
                &self.rows,
                cancel,
                &mut |done, total, detail| {
                    if let Some(progress) = progress {
                        progress.emit_progress(
                            drive,
                            SyncDrivePhase::BuildingSearchIndex,
                            done,
                            total,
                            "rows",
                            detail.map(str::to_owned),
                        );
                    }
                },
            )?
        };
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        if let Some(progress) = progress {
            let total = u64::try_from(row_count).unwrap_or(u64::MAX);
            progress.emit_progress(
                drive,
                SyncDrivePhase::BuildingSearchIndex,
                total,
                total,
                "rows",
                Some(String::from("serializing tables")),
            );
        }
        let _span = info_span!("serialize_search_index_tables", row_count).entered();
        let bytes = tables.into_bytes(self.header, row_count, &state_bytes)?;
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        Ok(bytes)
    }

    /// Write the search index to `output_path` atomically via a temporary file.
    ///
    /// # Errors
    ///
    /// Returns an error if the output file cannot be created or written,
    /// or if the temporary file cannot be renamed into place.
    pub fn write_to_path(self, output_path: impl AsRef<Path>) -> eyre::Result<()> {
        self.write_to_path_inner(output_path.as_ref(), None, None)
    }

    pub(crate) fn write_to_path_with_progress(
        self,
        output_path: &Path,
        cancel: &CancellationScope,
        progress: &SyncProgressReporter,
    ) -> eyre::Result<()> {
        self.write_to_path_inner(output_path, Some(cancel), Some(progress))
    }

    fn write_to_path_inner(
        self,
        output_path: &Path,
        cancel: Option<&CancellationScope>,
        progress: Option<&SyncProgressReporter>,
    ) -> eyre::Result<()> {
        let drive = self.header.drive_letter;
        let row_count = self.rows.len();
        let bytes = {
            let _span = info_span!(
                "serialize_search_index_bytes",
                row_count,
                output_path = %output_path.display(),
            )
            .entered();
            self.serialize(cancel, progress)?
        };

        let total_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if let Some(progress) = progress {
            progress.emit_progress(
                drive,
                SyncDrivePhase::WritingSearchIndex,
                0,
                total_bytes,
                "bytes",
                None,
            );
        }

        Self::stage_and_rename(output_path, |file| {
            let mut writer = std::io::BufWriter::new(file);
            let mut written = 0u64;
            let mut last_report = Instant::now();
            for chunk in bytes.chunks(4 * 1024 * 1024) {
                if let Some(cancel) = cancel {
                    CancellableWriter::new(&mut writer, cancel).write_all(chunk)?;
                    cancel.bail_if_cancelled()?;
                } else {
                    writer.write_all(chunk)?;
                }
                written = written.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
                if let Some(progress) = progress {
                    let now = Instant::now();
                    if now.duration_since(last_report) >= Duration::from_millis(60)
                        || written >= total_bytes
                    {
                        last_report = now;
                        progress.emit_progress(
                            drive,
                            SyncDrivePhase::WritingSearchIndex,
                            written,
                            total_bytes,
                            "bytes",
                            None,
                        );
                    }
                }
            }
            if let Some(progress) = progress {
                progress.emit_progress(
                    drive,
                    SyncDrivePhase::WritingSearchIndex,
                    total_bytes,
                    total_bytes,
                    "bytes",
                    Some(String::from("syncing & publishing")),
                );
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            if let Some(cancel) = cancel {
                cancel.bail_if_cancelled()?;
            }
            Ok(())
        })
    }

    fn stage_and_rename(
        output_path: &Path,
        stage: impl FnOnce(std::fs::File) -> eyre::Result<()>,
    ) -> eyre::Result<()> {
        let mut temp_path = output_path.as_os_str().to_os_string();
        temp_path.push(".tmp");
        let temp_path = std::path::PathBuf::from(temp_path);

        let file = std::fs::File::create(&temp_path).wrap_err_with(|| {
            format!(
                "Failed creating temporary search index file {}",
                temp_path.display()
            )
        })?;
        // Guard is created after the temporary file exists; `stage` owns `file` so its
        // handle is closed before either `rename` or drop cleanup runs on Windows.
        let temp_guard = StagedTempFileGuard::new(&temp_path);
        stage(file)?;

        std::fs::rename(&temp_path, output_path).wrap_err_with(|| {
            format!(
                "Failed atomically renaming search index file {} -> {}",
                temp_path.display(),
                output_path.display()
            )
        })?;
        temp_guard.disarm();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SearchIndexBytesMut;
    use crate::cancellation::CancellationToken;
    use crate::domain::DriveLetter;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::search_index_bytes::SearchIndexBytes;
    use std::io::Write;
    use std::path::PathBuf;
    use uom::si::information::byte;
    use uom::si::usize::Information;

    fn temp_sibling(path: &std::path::Path) -> PathBuf {
        let mut temp = path.as_os_str().to_os_string();
        temp.push(".tmp");
        PathBuf::from(temp)
    }

    #[test]
    fn write_to_path_removes_temp_file_when_rename_fails() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let output_dir = dir.path().join("C.mft_search_index");
        std::fs::create_dir(&output_dir)?;
        let temp_path = temp_sibling(&output_dir);

        let builder = SearchIndexBytesMut::new(SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(0),
            0,
        ));
        let error = builder
            .write_to_path(&output_dir)
            .expect_err("renaming temp file over an existing directory must fail");
        assert!(
            error
                .to_string()
                .contains("Failed atomically renaming search index file")
        );
        assert!(
            !temp_path.exists(),
            "temporary file {} must be cleaned up when rename fails",
            temp_path.display()
        );
        assert!(output_dir.is_dir());
        Ok(())
    }

    #[test]
    fn stage_and_rename_removes_temp_file_on_non_cancellation_write_error() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let output_path = dir.path().join("C.mft_search_index");
        std::fs::write(&output_path, b"existing index")?;
        let temp_path = temp_sibling(&output_path);

        let mut observed_temp = false;
        let error = SearchIndexBytesMut::stage_and_rename(&output_path, |mut file| {
            file.write_all(b"partial index bytes")?;
            observed_temp = temp_path.exists();
            Err(eyre::eyre!("simulated disk full while writing index"))
        })
        .expect_err("staging write error must fail publication");

        assert!(observed_temp);
        assert!(error.to_string().contains("simulated disk full"));
        assert!(
            !temp_path.exists(),
            "temporary file {} must be cleaned up on non-cancellation write errors",
            temp_path.display()
        );
        assert_eq!(std::fs::read(&output_path)?, b"existing index");
        Ok(())
    }

    #[test]
    fn write_to_path_with_cancel_removes_temp_file_when_cancelled() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let output_path = dir.path().join("C.mft_search_index");
        let temp_path = temp_sibling(&output_path);
        let token = CancellationToken::new();

        let error = token
            .with_scope(|scope| {
                SearchIndexBytesMut::stage_and_rename(&output_path, |mut file| {
                    file.write_all(b"partial cancelled index")?;
                    token.request_cancel("cancelled mid-write");
                    scope.bail_if_cancelled()?;
                    Ok(())
                })
            })
            .expect_err("cancelled staging must fail");

        assert!(error.to_string().contains("cancelled mid-write"));
        assert!(!temp_path.exists());
        assert!(!output_path.exists());
        Ok(())
    }

    #[test]
    fn write_to_path_publishes_index_and_leaves_no_temp_file() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let output_path = dir.path().join("C.mft_search_index");
        let temp_path = temp_sibling(&output_path);

        SearchIndexBytesMut::new(SearchIndexHeader::new(
            DriveLetter::C,
            Information::new::<byte>(4096),
            0,
        ))
        .write_to_path(&output_path)?;

        assert!(output_path.is_file());
        assert!(!temp_path.exists());
        let bytes = std::fs::read(&output_path)?;
        assert_eq!(
            SearchIndexBytes::new(&bytes).header()?.drive_letter,
            DriveLetter::C
        );
        Ok(())
    }
}
