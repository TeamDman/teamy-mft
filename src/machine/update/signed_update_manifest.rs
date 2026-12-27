use crate::machine::update::sha256::normalize_sha256_hex;
use facet::Facet;

/// Current schema version for [`SignedUpdateManifest`].
pub const SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Signed-update manifest describing the candidate daemon executable and monotonic
/// anti-rollback metadata submitted to `apply_signed_update`.
#[derive(Debug, Clone, PartialEq, Eq, Facet)]
#[facet(deny_unknown_fields)]
pub struct SignedUpdateManifest {
    pub schema_version: u32,
    pub target_service: String,
    pub app_version: String,
    pub git_revision: String,
    pub build_unix_ms: u64,
    pub update_sequence: u64,
    pub exe_sha256: String,
}

impl SignedUpdateManifest {
    /// Validate manifest schema version, required metadata, monotonic counters, and SHA-256 format.
    ///
    /// # Errors
    ///
    /// Returns an error if any field violates schema constraints.
    pub fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            self.schema_version == SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
            "Unsupported signed update manifest schema_version {} (expected {})",
            self.schema_version,
            SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION
        );
        validate_single_line_field("target_service", &self.target_service)?;
        validate_single_line_field("app_version", &self.app_version)?;
        validate_single_line_field("git_revision", &self.git_revision)?;
        eyre::ensure!(
            self.build_unix_ms > 0,
            "Signed update manifest build_unix_ms must be non-zero"
        );
        eyre::ensure!(
            self.update_sequence > 0,
            "Signed update manifest update_sequence must be non-zero"
        );
        let _ = normalize_sha256_hex(&self.exe_sha256)?;
        Ok(())
    }

    /// Build the canonical domain-separated payload signed by an optional Phase 4
    /// hardware co-signer key.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest fails validation.
    pub fn canonical_signing_payload(&self) -> eyre::Result<Vec<u8>> {
        self.validate()?;
        let exe_sha256 = normalize_sha256_hex(&self.exe_sha256)?;
        let payload = format!(
            "teamy-mft-signed-update-manifest-v1\n\
             schema_version={}\n\
             target_service={}\n\
             app_version={}\n\
             git_revision={}\n\
             build_unix_ms={}\n\
             update_sequence={}\n\
             exe_sha256={exe_sha256}\n",
            self.schema_version,
            self.target_service,
            self.app_version,
            self.git_revision,
            self.build_unix_ms,
            self.update_sequence,
        );
        Ok(payload.into_bytes())
    }
}

fn validate_single_line_field(name: &'static str, value: &str) -> eyre::Result<()> {
    eyre::ensure!(
        !value.trim().is_empty(),
        "Signed update manifest {name} must not be empty"
    );
    eyre::ensure!(
        value == value.trim(),
        "Signed update manifest {name} must not have leading or trailing whitespace"
    );
    eyre::ensure!(
        !value.contains('\n') && !value.contains('\r'),
        "Signed update manifest {name} must not contain newline characters"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION;
    use super::SignedUpdateManifest;

    fn sample_manifest() -> SignedUpdateManifest {
        SignedUpdateManifest {
            schema_version: SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
            target_service: String::from("teamy-mft-daemon"),
            app_version: String::from("0.7.1"),
            git_revision: String::from("d0495be"),
            build_unix_ms: 1_770_000_000_000,
            update_sequence: 42,
            exe_sha256: "A".repeat(64),
        }
    }

    #[test]
    fn valid_manifest_passes_and_normalizes_canonical_payload() -> eyre::Result<()> {
        let manifest = sample_manifest();
        manifest.validate()?;
        let payload = String::from_utf8(manifest.canonical_signing_payload()?)?;
        assert!(payload.contains(&format!("exe_sha256={}", "a".repeat(64))));
        Ok(())
    }

    #[test]
    fn invalid_manifest_fields_are_rejected() {
        let mut wrong_schema = sample_manifest();
        wrong_schema.schema_version = 2;
        let _ = wrong_schema.validate().expect_err("schema 2 must fail");

        let mut zero_sequence = sample_manifest();
        zero_sequence.update_sequence = 0;
        let _ = zero_sequence.validate().expect_err("sequence 0 must fail");

        let mut zero_build = sample_manifest();
        zero_build.build_unix_ms = 0;
        let _ = zero_build
            .validate()
            .expect_err("build_unix_ms 0 must fail");

        let mut bad_sha = sample_manifest();
        bad_sha.exe_sha256 = String::from("not-hex");
        let _ = bad_sha.validate().expect_err("bad sha256 must fail");

        let mut newline_service = sample_manifest();
        newline_service.target_service = String::from("teamy-mft-daemon\nextra");
        let _ = newline_service
            .validate()
            .expect_err("newline in target_service must fail");
    }
}
