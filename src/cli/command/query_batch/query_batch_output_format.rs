use arbitrary::Arbitrary;
use facet::Facet;

/// Output framing for `teamy-mft query-batch`.
#[derive(Default, Facet, Arbitrary, Clone, Copy, Debug, Eq, PartialEq, strum::Display)]
#[repr(u8)]
#[strum(serialize_all = "kebab-case")]
#[facet(rename_all = "kebab-case")]
pub enum QueryBatchOutputFormat {
    /// Choose `text` on an interactive terminal and `ndjson` when stdout is redirected.
    #[default]
    Auto,
    /// One JSON [`crate::query::BatchLookupHit`] object per line.
    Ndjson,
    /// JSON array of [`crate::query::BatchLookupHit`] objects.
    Json,
    /// RFC 4180 CSV with header `needle_index,path,has_deleted_entries,frn,size_bytes,modified_unix_ms`.
    Csv,
    /// Tab-separated `<needle_index>\t<path>` lines.
    Text,
}
