/// Verified Authenticode leaf certificate identity returned by [`crate::machine::update::AuthenticodeVerifier`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSignatureInfo {
    /// Lowercase 64-character SHA-256 thumbprint of the leaf signing certificate.
    pub signer_sha256: String,
    /// X.500 subject distinguished name of the leaf signing certificate.
    pub subject: String,
}
