use crate::domain::DriveLetter;

/// Upfront planned drive metadata announced at the start of a sync run.
#[derive(Debug, Clone, PartialEq, Eq, vox::facet::Facet)]
pub struct SyncPlannedDrive {
    pub drive_letter: DriveLetter,
    /// Estimated raw `.mft` size in bytes (`0` when unknown).
    pub estimated_mft_bytes: u64,
    /// Estimated peak RAM working set during search-index build in bytes (`0` when skipped).
    pub estimated_index_ram_bytes: u64,
    /// Whether this drive is skipped because an existing base index is retained.
    pub skipped: bool,
}
