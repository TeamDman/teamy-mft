use crate::machine::update::sha256::normalize_sha256_hex;
use facet::Facet;

/// Current schema version for [`AppliedUpdateState`].
pub const UPDATE_STATE_SCHEMA_VERSION: u32 = 1;

/// Monotonic record of the last signed update applied to the privileged service.
#[derive(Debug, Clone, PartialEq, Eq, Facet)]
#[facet(deny_unknown_fields)]
pub struct AppliedUpdateState {
    pub schema_version: u32,
    pub last_update_sequence: u64,
    pub last_build_unix_ms: u64,
    pub last_applied_sha256: String,
    pub last_git_revision: String,
    pub last_applied_unix_ms: u64,
}

impl AppliedUpdateState {
    /// Validate persisted update state invariants.
    ///
    /// # Errors
    ///
    /// Returns an error if the schema version or fields are invalid.
    pub fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            self.schema_version == UPDATE_STATE_SCHEMA_VERSION,
            "Unsupported update_state schema_version {} (expected {})",
            self.schema_version,
            UPDATE_STATE_SCHEMA_VERSION
        );
        eyre::ensure!(
            self.last_update_sequence > 0,
            "Persisted update state last_update_sequence must be non-zero"
        );
        eyre::ensure!(
            self.last_build_unix_ms > 0,
            "Persisted update state last_build_unix_ms must be non-zero"
        );
        eyre::ensure!(
            !self.last_git_revision.trim().is_empty(),
            "Persisted update state last_git_revision must not be empty"
        );
        let _ = normalize_sha256_hex(&self.last_applied_sha256)?;
        Ok(())
    }
}
