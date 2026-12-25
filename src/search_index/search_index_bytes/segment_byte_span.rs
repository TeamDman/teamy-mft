use super::SearchIndexPathSegmentView;

/// Compact byte-offset descriptor for one deduplicated path segment in a mapped search index.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) struct SegmentByteSpan {
    pub(super) display_start: usize,
    pub(super) display_len: u32,
    pub(super) normalized_len: u32,
}

impl SegmentByteSpan {
    #[inline]
    pub(super) fn view(self, bytes: &[u8]) -> SearchIndexPathSegmentView<'_> {
        let display_end = self.display_start + self.display_len as usize;
        let normalized_end = display_end + self.normalized_len as usize;
        let display_bytes = &bytes[self.display_start..display_end];
        let normalized_bytes = &bytes[display_end..normalized_end];
        // SAFETY: `SegmentByteSpan` is constructed only by `SearchIndexBytes::parse_cached_layout`,
        // which validates bounds (and validates UTF-8 in `ParseMode::Validated`, or trusts indexes
        // written from Rust `str` values by this binary in `ParseMode::Trusted`).
        let normalized = unsafe { std::str::from_utf8_unchecked(normalized_bytes) };
        SearchIndexPathSegmentView {
            display_bytes,
            normalized,
        }
    }
}
