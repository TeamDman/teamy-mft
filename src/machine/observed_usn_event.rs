use crate::domain::DriveLetter;
use std::path::PathBuf;

/// A diagnostic journal event enriched with paths from the updated identity graph.
/// Projection can include historical deleted names as well as current names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedUsnEvent {
    pub drive_letter: DriveLetter,
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: u64,
    pub reason: u32,
    pub reason_names: Vec<&'static str>,
    pub is_directory: bool,
    pub timestamp_unix_ms: Option<i64>,
    pub name: String,
    pub projected_paths: Vec<PathBuf>,
}
