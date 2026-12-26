/// One serialized terminal row pointer and its optional NTFS file metadata.
#[derive(Debug, Clone, Copy)]
pub(super) struct SearchIndexTerminalRecord {
    pub(super) terminal_node_index: u32,
    pub(super) has_deleted_entries: bool,
    pub(super) frn: Option<u64>,
    pub(super) modified_unix_ms: Option<i64>,
    pub(super) size_bytes: Option<u64>,
}
