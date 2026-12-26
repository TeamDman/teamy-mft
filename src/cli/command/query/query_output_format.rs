use arbitrary::Arbitrary;
use facet::Facet;

/// Output framing for `teamy-mft query`.
#[derive(Default, Facet, Arbitrary, Clone, Copy, Debug, Eq, PartialEq, strum::Display)]
#[repr(u8)]
#[strum(serialize_all = "kebab-case")]
#[facet(rename_all = "kebab-case")]
pub enum QueryOutputFormat {
    /// Human-readable path output (default; preserves existing line/column output).
    #[default]
    Text,
    /// JSON array of [`crate::query::QueryResultRow`] objects including FRN, size, and mtime metadata.
    Json,
    /// One JSON [`crate::query::QueryResultRow`] object per line.
    Ndjson,
    /// RFC 4180 CSV with header `path,has_deleted_entries,is_filtered,frn,size_bytes,modified_unix_ms`.
    Csv,
}
