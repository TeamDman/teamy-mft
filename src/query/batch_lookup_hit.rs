use crate::query::Pathlike;
use facet::Facet;

/// One indexed path matched by a specific needle in a [`super::BatchLookupRequest`].
#[derive(Facet, PartialEq, Eq, Debug, Clone)]
#[facet(rename_all = "kebab-case")]
pub struct BatchLookupHit {
    /// Zero-based index into [`super::BatchLookupRequest::needles`].
    pub needle_index: u32,
    /// Full NTFS path for the matched row.
    pub path: Pathlike,
    /// Whether this path currently has deleted MFT entries.
    pub has_deleted_entries: bool,
    /// Full NTFS file reference number (48-bit record number + 16-bit sequence), if known.
    pub frn: Option<u64>,
    /// Logical byte size for files (`None` for directories or when unknown).
    pub size_bytes: Option<u64>,
    /// Last data-modification time in Unix milliseconds, if known.
    pub modified_unix_ms: Option<i64>,
}

// SAFETY: `BatchLookupHit` owns all of its fields and does not expose borrowed
// data in its wire representation, so reborrowing can use the same shape.
unsafe impl vox_types::Reborrow for BatchLookupHit {
    type Ref<'a> = BatchLookupHit;
}
