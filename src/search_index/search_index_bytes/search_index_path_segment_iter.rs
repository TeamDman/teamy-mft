use super::ParsedSearchIndex;
use super::SearchIndexPathSegmentView;

/// Walk a path from its terminal component toward the drive root.
#[derive(Debug, Clone)]
pub struct SearchIndexPathSegmentIter<'a> {
    pub(super) parsed: ParsedSearchIndex<'a>,
    pub(super) next_node_index: Option<u32>,
}

impl<'a> Iterator for SearchIndexPathSegmentIter<'a> {
    type Item = SearchIndexPathSegmentView<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let node_index = self.next_node_index?;
        let segment = self.parsed.node_segment(node_index);
        self.next_node_index = self.parsed.node_parent(node_index);
        Some(segment)
    }
}
