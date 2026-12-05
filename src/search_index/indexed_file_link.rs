/// One current or historical directory entry for an indexed NTFS file.
///
/// The containing [`super::IndexedFileRecord`] supplies the child's identity.
/// Multiple links can name the same child, including distinct hard links in one
/// directory. The parent/name pair identifies a link within that record.
/// Removed names remain as deleted links so replay can suppress their old paths.
/// Component validity and duplicate links are checked by the containing record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFileLink {
    /// Full parent file reference: the record number plus its reuse sequence.
    /// Matching only the record number could attach a child to a different directory.
    pub parent_frn: u64,
    /// A single filename component, preserving its recorded spelling and case.
    /// It cannot be empty, `.` or `..`, or contain a path separator or NUL.
    pub name: String,
    /// Whether this parent/name link has been removed. Other links to the child
    /// may still be live; this flag does not mean that the entire file is deleted.
    pub is_deleted: bool,
}
