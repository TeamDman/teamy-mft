use super::SearchIndexSerializationTables;
use crate::search_index::IndexState;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use eyre::Context;
use eyre::bail;
use std::io::Write;
use std::path::Path;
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
        self.serialize(None)
    }

    pub(crate) fn into_inner_with_cancel(
        self,
        cancel: &CancellationScope,
    ) -> eyre::Result<Vec<u8>> {
        self.serialize(Some(cancel))
    }

    fn serialize(self, cancel: Option<&CancellationScope>) -> eyre::Result<Vec<u8>> {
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
        let state_bytes = self
            .state
            .as_ref()
            .map(|state| state.encode_inner(cancel))
            .transpose()?
            .unwrap_or_default();
        let tables = {
            let _span =
                info_span!("collect_search_index_tables", row_count = self.rows.len()).entered();
            SearchIndexSerializationTables::collect(&self.rows, cancel)?
        };
        if let Some(cancel) = cancel {
            cancel.bail_if_cancelled()?;
        }
        let _span =
            info_span!("serialize_search_index_tables", row_count = self.rows.len()).entered();
        let bytes = tables.into_bytes(self.header, self.rows.len(), &state_bytes)?;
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
        self.write_to_path_inner(output_path.as_ref(), None)
    }

    pub(crate) fn write_to_path_with_cancel(
        self,
        output_path: &Path,
        cancel: &CancellationScope,
    ) -> eyre::Result<()> {
        self.write_to_path_inner(output_path, Some(cancel))
    }

    fn write_to_path_inner(
        self,
        output_path: &Path,
        cancel: Option<&CancellationScope>,
    ) -> eyre::Result<()> {
        let mut temp_path = output_path.as_os_str().to_os_string();
        temp_path.push(".tmp");
        let temp_path = std::path::PathBuf::from(temp_path);
        let row_count = self.rows.len();
        let bytes = {
            let _span = info_span!(
                "serialize_search_index_bytes",
                row_count,
                output_path = %output_path.display(),
            )
            .entered();
            self.serialize(cancel)?
        };

        let file = std::fs::File::create(&temp_path).wrap_err_with(|| {
            format!(
                "Failed creating temporary search index file {}",
                temp_path.display()
            )
        })?;
        let staged = (|| {
            let mut writer = std::io::BufWriter::new(file);
            if let Some(cancel) = cancel {
                CancellableWriter::new(&mut writer, cancel).write_all(&bytes)?;
                cancel.bail_if_cancelled()?;
            } else {
                writer.write_all(&bytes)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            if let Some(cancel) = cancel {
                cancel.bail_if_cancelled()?;
            }
            eyre::Ok(())
        })();
        if staged.is_err() && cancel.is_some_and(|cancel| cancel.bail_if_cancelled().is_err()) {
            let _ = std::fs::remove_file(&temp_path);
        }
        staged?;

        std::fs::rename(&temp_path, output_path).wrap_err_with(|| {
            format!(
                "Failed atomically renaming search index file {} -> {}",
                temp_path.display(),
                output_path.display()
            )
        })?;

        Ok(())
    }
}
