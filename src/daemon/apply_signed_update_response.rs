#[derive(Debug, Clone, PartialEq, Eq, vox::facet::Facet)]
pub struct ApplySignedUpdateResponse {
    pub staged_sha256: String,
    pub signer_sha256: String,
    pub update_sequence: u64,
    pub restarting: bool,
}
