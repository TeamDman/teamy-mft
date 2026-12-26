use arbitrary::Arbitrary;
use facet::Facet;

/// Matching strategy used by a multi-needle [`super::BatchLookupRequest`].
#[derive(Default, Facet, Arbitrary, Clone, Copy, Debug, Eq, PartialEq, strum::Display)]
#[repr(u8)]
#[strum(serialize_all = "kebab-case")]
#[facet(rename_all = "kebab-case")]
pub enum BatchLookupMode {
    /// Match `[token]` spans in terminal filenames via the v9 bracketed-token trie in O(1) per needle.
    /// Platform-prefixed tags such as `[yt_<id>]` match both `yt_<id>` and `<id>`.
    #[default]
    BracketedToken,
    /// Match an entire path segment via the normalized-segment trie in O(1) per needle.
    ExactSegment,
    /// Match arbitrary substrings across path segments using a single parallel Aho-Corasick scan.
    Substring,
    /// Match 64-bit NTFS file reference numbers (decimal or `0x`-prefixed hex) in O(log N) per needle.
    Frn,
}
