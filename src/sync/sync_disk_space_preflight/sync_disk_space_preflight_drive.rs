use crate::domain::DriveLetter;
use crate::sync::SyncDecision;

/// Disk-space inputs for one planned drive in a sync operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncDiskSpacePreflightDrive {
    pub drive_letter: DriveLetter,
    pub decision: SyncDecision,
    /// Estimated `.mft` size in bytes (`MftValidDataLength` for `MftAndIndex`,
    /// existing `.mft` size for `Index`), when known.
    pub estimated_mft_bytes: Option<u64>,
    /// Existing `.mft` size on disk in `sync_dir`, or `0` if absent.
    pub existing_mft_bytes: u64,
    /// Existing `.mft_search_index` size on disk in `sync_dir`, or `0` if absent.
    pub existing_index_bytes: u64,
}

impl SyncDiskSpacePreflightDrive {
    #[must_use]
    pub(super) fn mft_staging_bytes(&self) -> u64 {
        match self.decision {
            SyncDecision::MftAndIndex => self.estimated_mft_bytes.unwrap_or(0),
            SyncDecision::Index | SyncDecision::Skip => 0,
        }
    }

    #[must_use]
    pub(super) fn index_staging_bytes(&self) -> u64 {
        match self.decision {
            SyncDecision::MftAndIndex | SyncDecision::Index => self.existing_index_bytes,
            SyncDecision::Skip => 0,
        }
    }

    #[must_use]
    pub(super) fn peak_drive_staging_bytes(&self) -> u64 {
        self.mft_staging_bytes().max(self.index_staging_bytes())
    }
}
