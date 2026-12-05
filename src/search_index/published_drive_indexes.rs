use crate::machine::DriveArtifactInfo;
use crate::search_index::IndexStateIdentity;
use crate::search_index::MappedSearchIndex;
use crate::search_index::PublishedIndexRevision;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use teamy_cancellation::CancellationScope;
use tracing::debug;

/// A consistent base/overlay pair whose mappings survive later publications.
///
/// Capture retries when publication changes while the files are opened. Once captured,
/// both mappings remain readable even if their paths are replaced during graph decoding.
/// The revision identifies that captured state; it does not promise it is still latest.
#[derive(Debug)]
pub(crate) struct PublishedDriveIndexes {
    /// Publication locations used to capture this drive's indexes.
    pub paths: DriveArtifactInfo,
    /// Immutable base mapping pinned for the lifetime of this capture.
    pub base: MappedSearchIndex,
    /// Matching-generation overlay, including zero-row overlays carrying replay state.
    pub overlay: Option<MappedSearchIndex>,
    /// Identity used to detect replacement before a later publication or refresh.
    pub revision: PublishedIndexRevision,
}

impl PublishedDriveIndexes {
    /// Pin a consistent pair before spending time decoding the persisted graph.
    ///
    /// # Errors
    ///
    /// Returns an error for missing or invalid indexes, failed mapping, or cancellation.
    /// Concurrent replacement retries only the capture; it does not force graph decoding.
    pub fn open(paths: DriveArtifactInfo, cancel: &CancellationScope) -> eyre::Result<Self> {
        loop {
            cancel.bail_if_cancelled()?;
            let revision = PublishedIndexRevision::load(&paths)?;
            let base = MappedSearchIndex::open(&paths.base_index_path)?;
            let overlay = base.matching_overlay(&paths)?;
            if PublishedIndexRevision::load(&paths)? != revision
                || SearchIndexBytes::new(base.bytes()).state_identity()?
                    != Some(IndexStateIdentity::Base(revision.base_generation))
            {
                debug!(drive = %paths.drive_letter, "Retrying index capture after concurrent publication");
                continue;
            }
            return Ok(Self {
                paths,
                base,
                overlay,
                revision,
            });
        }
    }
}
