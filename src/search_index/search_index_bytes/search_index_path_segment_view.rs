use std::borrow::Cow;

/// Display spelling and normalized lookup text for one borrowed path component.
#[derive(Debug, Clone, Copy)]
pub struct SearchIndexPathSegmentView<'a> {
    pub(super) display_bytes: &'a [u8],
    pub normalized: &'a str,
}

impl<'a> SearchIndexPathSegmentView<'a> {
    #[must_use]
    pub fn display_bytes(&self) -> &'a [u8] {
        self.display_bytes
    }

    #[must_use]
    pub fn display_lossy(&self) -> Cow<'a, str> {
        String::from_utf8_lossy(self.display_bytes)
    }
}
