use super::SearchIndexExtensionSuffixView;

/// Compact byte-offset descriptor for one normalized extension suffix in a mapped search index.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) struct ExtensionByteSpan {
    pub(super) normalized_start: usize,
    pub(super) normalized_len: u32,
}

impl ExtensionByteSpan {
    #[inline]
    pub(super) fn view(self, bytes: &[u8]) -> SearchIndexExtensionSuffixView<'_> {
        let normalized_end = self.normalized_start + self.normalized_len as usize;
        let normalized_bytes = &bytes[self.normalized_start..normalized_end];
        // SAFETY: `ExtensionByteSpan` is constructed only by `SearchIndexBytes::parse_cached_layout`,
        // which validates bounds (and validates UTF-8 in `ParseMode::Validated`, or trusts indexes
        // written from Rust `str` values by this binary in `ParseMode::Trusted`).
        let normalized_suffix = unsafe { std::str::from_utf8_unchecked(normalized_bytes) };
        SearchIndexExtensionSuffixView { normalized_suffix }
    }
}
