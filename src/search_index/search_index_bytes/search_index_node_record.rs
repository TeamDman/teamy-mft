/// One path component and its parent node in the serialized path table.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexNodeRecord {
    pub(super) segment_id: u32,
    pub(super) parent_node_index: u32,
}
