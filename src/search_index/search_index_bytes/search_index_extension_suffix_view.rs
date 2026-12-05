/// A borrowed normalized filename suffix, including its leading dot.
#[derive(Debug, Clone, Copy)]
pub struct SearchIndexExtensionSuffixView<'a> {
    pub normalized_suffix: &'a str,
}
