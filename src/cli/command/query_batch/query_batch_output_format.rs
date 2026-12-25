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
    /// Tab-separated `<needle_index>\t<path>` lines.
    Text,
}
