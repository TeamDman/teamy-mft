use crate::query::BatchLookupMode;
use crate::windows_utils::storage::DriveLetterPattern;
use facet::Facet;

/// Transport-ready request to resolve many identifiers or needles in a single MFT lookup.
#[derive(Facet, PartialEq, Eq, Debug, Default, Clone)]
#[facet(rename_all = "kebab-case")]
pub struct BatchLookupRequest {
    /// Needles to resolve; each [`super::BatchLookupHit`] reports its `0`-based `needle_index`.
    pub needles: Vec<String>,
    /// Lookup strategy to apply to every needle in this batch.
    pub mode: BatchLookupMode,
    /// Require exact case matching against the original NTFS display filename/segment.
    pub case_sensitive: bool,
    /// Optional terminal file-extension filters (e.g. `.mkv`, `.mp4`, `.json`). Empty matches all.
    pub extensions: Vec<String>,
    /// Optional path scopes (directories include descendants; files match exactly). Multiple entries are `OR`ed.
    pub r#in: Vec<String>,
    /// Drive letter pattern to match drives whose cached MFTs will be queried.
    pub drive_letter_pattern: DriveLetterPattern,
    /// Include paths that contain one or more deleted MFT entries.
    pub include_deleted: bool,
    /// Show only paths that contain one or more deleted MFT entries.
    pub only_deleted: bool,
}
