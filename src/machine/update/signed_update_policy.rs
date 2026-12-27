use crate::machine::update::sha256::normalize_sha256_hex;
use facet::Facet;

/// Code Signing Enhanced Key Usage OID (`id-kp-codeSigning`, RFC 5280).
pub const CODE_SIGNING_EKU_OID: &str = "1.3.6.1.5.5.7.3.3";

fn default_required_eku_oid() -> String {
    String::from(CODE_SIGNING_EKU_OID)
}

/// Admin-configured policy stored inside `machine_config.json` governing unattended
/// signed self-updates verified by the `LocalSystem` daemon.
#[derive(Debug, Clone, PartialEq, Eq, Facet)]
#[facet(deny_unknown_fields)]
pub struct SignedUpdatePolicy {
    /// Pinned SHA-256 thumbprint (64 lowercase hex characters) of the authorized
    /// Tier 1 Authenticode leaf signing certificate.
    pub pinned_signer_sha256: String,

    /// Enhanced Key Usage OID that must be explicitly present on the leaf signing
    /// certificate (defaults to Code Signing `1.3.6.1.5.5.7.3.3`).
    #[facet(default = default_required_eku_oid())]
    pub required_eku_oid: String,

    /// Optional Phase 4 hardware co-signer public key (Base64-encoded X.509 DER SPKI
    /// ECDSA P-256). When present, updates fail closed unless a valid co-signature is supplied.
    #[facet(default)]
    pub phone_cosigner_p256_spki_b64: Option<String>,
}

impl SignedUpdatePolicy {
    /// Construct a policy pinning `pinned_signer_sha256` with the default Code Signing EKU.
    ///
    /// # Errors
    ///
    /// Returns an error if `pinned_signer_sha256` is not a valid 64-character hex SHA-256 digest.
    pub fn new(pinned_signer_sha256: &str) -> eyre::Result<Self> {
        let policy = Self {
            pinned_signer_sha256: normalize_sha256_hex(pinned_signer_sha256)?,
            required_eku_oid: String::from(CODE_SIGNING_EKU_OID),
            phone_cosigner_p256_spki_b64: None,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validate all fields of this signed-update policy.
    ///
    /// # Errors
    ///
    /// Returns an error if the pinned thumbprint, required EKU OID, or optional
    /// ECDSA P-256 co-signer SPKI is malformed.
    pub fn validate(&self) -> eyre::Result<()> {
        let _ = normalize_sha256_hex(&self.pinned_signer_sha256)?;
        validate_numeric_oid(&self.required_eku_oid)?;
        if let Some(spki_b64) = &self.phone_cosigner_p256_spki_b64 {
            crate::machine::update::phone_cosignature::validate_p256_spki_b64(spki_b64)?;
        }
        Ok(())
    }

    /// Return a validated copy with `pinned_signer_sha256` normalized to lowercase hex.
    ///
    /// # Errors
    ///
    /// Returns an error if any policy field fails validation.
    pub fn normalized(&self) -> eyre::Result<Self> {
        self.validate()?;
        Ok(Self {
            pinned_signer_sha256: normalize_sha256_hex(&self.pinned_signer_sha256)?,
            required_eku_oid: self.required_eku_oid.clone(),
            phone_cosigner_p256_spki_b64: self
                .phone_cosigner_p256_spki_b64
                .as_deref()
                .map(|value| value.trim().to_owned()),
        })
    }
}

fn validate_numeric_oid(oid: &str) -> eyre::Result<()> {
    eyre::ensure!(!oid.is_empty(), "required_eku_oid must not be empty");
    let mut parts = 0usize;
    for segment in oid.split('.') {
        eyre::ensure!(
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()),
            "required_eku_oid `{oid}` is not a valid dotted numeric OID"
        );
        parts += 1;
    }
    eyre::ensure!(
        parts >= 2,
        "required_eku_oid `{oid}` must contain at least two numeric arcs"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::CODE_SIGNING_EKU_OID;
    use super::SignedUpdatePolicy;

    #[test]
    fn normalizes_uppercase_thumbprint_and_defaults_eku() -> eyre::Result<()> {
        let json = r#"{
            "pinned_signer_sha256": "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF"
        }"#;
        let policy = facet_json::from_str::<SignedUpdatePolicy>(json)?.normalized()?;
        assert_eq!(
            policy.pinned_signer_sha256,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );
        assert_eq!(policy.required_eku_oid, CODE_SIGNING_EKU_OID);
        assert_eq!(policy.phone_cosigner_p256_spki_b64, None);
        Ok(())
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_thumbprints() {
        let with_unknown = r#"{
            "pinned_signer_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "unexpected": true
        }"#;
        let _ = facet_json::from_str::<SignedUpdatePolicy>(with_unknown)
            .expect_err("unknown fields must be rejected");
        let _ = SignedUpdatePolicy::new("deadbeef").expect_err("short thumbprint must fail");
    }
}
