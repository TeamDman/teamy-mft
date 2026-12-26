use crate::cli::RecoveryCommand;
use crate::machine::DriveArtifactInfo;
use crate::search_index::IndexStateIdentity;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexRowIter;
use crate::windows_utils::storage::DriveLetterPattern;
use eyre::Context;
use eyre::bail;
use memmap2::Mmap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// A mapped query index whose bytes remain readable after atomic file replacement.
#[derive(Debug)]
pub struct MappedSearchIndex {
    mmap: Mmap,
    pub header: SearchIndexHeader,
}

impl MappedSearchIndex {
    /// Open and validate a memory-mapped search index file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened or mapped, if the header
    /// cannot be parsed, or if the index version is unsupported.
    pub fn open(path: impl AsRef<Path>) -> eyre::Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)
            .wrap_err_with(|| format!("Failed opening search index file {}", path.display()))?;

        // SAFETY: `file` remains alive for the duration of this call, and the
        // resulting `Mmap` owns its mapping independently after creation.
        let mmap = unsafe { Mmap::map(&file) }.wrap_err_with(|| {
            format!("Failed memory-mapping search index file {}", path.display())
        })?;

        let search_index_bytes = SearchIndexBytes::new(&mmap);
        let version = search_index_bytes.version()?;
        if version != SEARCH_INDEX_VERSION {
            let drive_pattern = SearchIndexHeader::drive_letter_hint(&mmap)
                .map_or_else(DriveLetterPattern::default, |drive| {
                    DriveLetterPattern(drive.to_string())
                });
            let recovery = RecoveryCommand::RebuildSearchIndex(drive_pattern).render()?;
            bail!(
                "Unsupported search index version {} in {}. Run `{}` to rebuild the stale index.",
                version,
                path.display(),
                recovery
            );
        }
        let header = search_index_bytes.header().wrap_err_with(|| {
            format!("Failed parsing search index header from {}", path.display())
        })?;

        Ok(Self { mmap, header })
    }

    /// Open the overlay belonging to this base index generation.
    ///
    /// # Errors
    ///
    /// Returns an error if the overlay cannot be inspected or mapped, or either
    /// index has a malformed persisted identity prefix.
    pub fn matching_overlay(&self, paths: &DriveArtifactInfo) -> eyre::Result<Option<Self>> {
        if !paths.overlay_index_path.try_exists().wrap_err_with(|| {
            format!(
                "Failed inspecting overlay index {}",
                paths.overlay_index_path.display()
            )
        })? {
            return Ok(None);
        }
        let base_identity = SearchIndexBytes::new(self.bytes()).state_identity()?;
        if matches!(base_identity, Some(IndexStateIdentity::Base(_))) {
            let mut file = File::open(&paths.overlay_index_path)?;
            let mut prefix = [0_u8; SearchIndexHeader::VERSION_PREFIX_LEN];
            file.read_exact(&mut prefix)?;
            let version = SearchIndexBytes::new(&prefix).version()?;
            if version != SEARCH_INDEX_VERSION {
                tracing::warn!(
                    overlay_path = %paths.overlay_index_path.display(),
                    version,
                    "Ignoring obsolete overlay left beside a rebuilt base index"
                );
                return Ok(None);
            }
        }
        let overlay = Self::open(&paths.overlay_index_path).wrap_err_with(|| {
            format!(
                "Failed opening overlay index {}",
                paths.overlay_index_path.display()
            )
        })?;
        let overlay_identity = SearchIndexBytes::new(overlay.bytes()).state_identity()?;
        let matches_generation = match (base_identity, overlay_identity) {
            (None, None) => true,
            (Some(IndexStateIdentity::Base(base)), Some(IndexStateIdentity::Overlay(overlay))) => {
                base == overlay
            }
            _ => false,
        };
        if !matches_generation || self.header.drive_letter != overlay.header.drive_letter {
            tracing::warn!(
                base_path = %paths.base_index_path.display(),
                overlay_path = %paths.overlay_index_path.display(),
                ?base_identity,
                ?overlay_identity,
                "Ignoring overlay that does not belong to the published base index"
            );
            return Ok(None);
        }
        Ok((overlay.header.node_count > 0 || overlay_identity.is_some()).then_some(overlay))
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.mmap
    }

    /// Iterate over path rows from the mapped search index without allocating.
    ///
    /// # Errors
    ///
    /// Returns an error if the stored node count does not fit in `usize`.
    pub fn row_views(&self) -> eyre::Result<SearchIndexRowIter<'_>> {
        SearchIndexBytes::new(&self.mmap).row_views()
    }

    /// Parse all path rows from the mapped search index.
    ///
    /// # Errors
    ///
    /// Returns an error if the mapped bytes are truncated or malformed,
    /// or if a row path is not valid UTF-8.
    pub fn rows(&self) -> eyre::Result<Vec<SearchIndexPathRow>> {
        let node_count = usize::try_from(self.header.node_count).wrap_err_with(|| {
            format!(
                "Search index node count {} does not fit into usize",
                self.header.node_count
            )
        })?;
        let mut rows = Vec::with_capacity(node_count);

        for row in self.row_views()? {
            rows.push(row?.to_owned());
        }

        Ok(rows)
    }

    /// Resolve all rows carrying `frn` in O(log N) using the v10 sorted FRN table.
    ///
    /// # Errors
    ///
    /// Returns an error if the mapped search index tables are malformed.
    pub fn lookup_frn(&self, frn: u64) -> eyre::Result<Vec<SearchIndexPathRow>> {
        let parsed = SearchIndexBytes::new(&self.mmap).parse_trusted_for_query()?;
        let row_indices = parsed.row_indices_for_frn(frn);
        let mut rows = Vec::with_capacity(row_indices.len());
        for row_index in row_indices {
            rows.push(parsed.row_view(row_index as usize)?.to_owned());
        }
        Ok(rows)
    }

    /// Return the newest `modified_unix_ms` among live entries under `prefix`, excluding any
    /// entry with a path segment below `prefix` matching `excluded_segments` (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns an error if the mapped search index tables are malformed.
    pub fn subtree_max_modified_unix_ms(
        &self,
        prefix: impl AsRef<Path>,
        excluded_segments: &[&str],
    ) -> eyre::Result<Option<i64>> {
        let parsed = SearchIndexBytes::new(&self.mmap).parse_trusted_for_query()?;
        let raw = prefix.as_ref().to_string_lossy();
        let trimmed = raw
            .strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix(r"\??\"))
            .unwrap_or(raw.as_ref());
        let prefix_components = trimmed
            .split(['\\', '/'])
            .filter(|segment| !segment.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let excluded = excluded_segments
            .iter()
            .map(|segment| segment.to_lowercase())
            .collect::<Vec<_>>();
        parsed.subtree_max_modified_unix_ms(&prefix_components, &excluded, None)
    }
}

#[cfg(test)]
mod tests;
