use crate::machine::update::SignedUpdateManifest;

#[derive(Debug, Clone, PartialEq, Eq, vox::facet::Facet)]
pub struct ApplySignedUpdateRequest {
    pub candidate_exe_path: String,
    pub manifest: SignedUpdateManifest,
    pub phone_cosignature_b64: Option<String>,
}
