use crate::machine::security::create_private_snapshot_with_affix;
use crate::machine::security::restrict_service_binary_path;
use crate::machine::security::verify_no_reparse_point_in_path;
use crate::machine::security::verify_not_reparse_point;
use crate::machine::update::AppliedUpdateState;
use crate::machine::update::SignedUpdateManifest;
use crate::machine::update::applied_update_state::UPDATE_STATE_SCHEMA_VERSION;
use crate::machine::update::sha256::normalize_sha256_hex;
use crate::paths::EnsureParentDirExists;
use eyre::ContextCompat;
use eyre::WrapErr;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

/// File name for persisted monotonic anti-rollback state under the machine root.
pub const UPDATE_STATE_FILE_NAME: &str = "update_state.json";

/// Canonical production path for `update_state.json` under `%ProgramData%\teamy_mft`.
#[must_use]
pub fn default_update_state_path() -> PathBuf {
    crate::machine::config::machine_root_dir().join(UPDATE_STATE_FILE_NAME)
}

/// Persistent monotonic store defeating rollback and replay of older signed executables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateStateStore {
    path: PathBuf,
}

impl UpdateStateStore {
    /// Construct a store backed by `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Construct a store backed by `<machine_root>/update_state.json`.
    #[must_use]
    pub fn for_machine_root() -> Self {
        Self::new(default_update_state_path())
    }

    /// Return the underlying state file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the last applied update state if the file exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the path crosses a reparse point, cannot be read, or fails validation.
    pub fn load(&self) -> eyre::Result<Option<AppliedUpdateState>> {
        verify_no_reparse_point_in_path(&self.path)?;
        verify_not_reparse_point(&self.path)?;
        match std::fs::read_to_string(&self.path) {
            Ok(content) => {
                let state =
                    facet_json::from_str::<AppliedUpdateState>(&content).map_err(|error| {
                        eyre::eyre!("Failed parsing {}: {error}", self.path.display())
                    })?;
                state.validate()?;
                Ok(Some(state))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error)
                .wrap_err_with(|| format!("Failed reading update state {}", self.path.display())),
        }
    }

    /// Verify that `manifest` is strictly newer than both the running daemon build and
    /// any previously applied update recorded on disk.
    ///
    /// # Errors
    ///
    /// Returns an error if `manifest` is invalid, rolls back or replays `update_sequence`,
    /// or has a `build_unix_ms` that is not strictly greater than the persisted and running builds.
    pub fn verify_monotonic(
        &self,
        manifest: &SignedUpdateManifest,
        running_build_unix_ms: u64,
    ) -> eyre::Result<()> {
        manifest.validate()?;
        eyre::ensure!(
            manifest.build_unix_ms > running_build_unix_ms,
            "Rejected rollback/replay: manifest build_unix_ms ({}) must be strictly greater than running daemon build_unix_ms ({running_build_unix_ms})",
            manifest.build_unix_ms
        );
        if let Some(state) = self.load()? {
            eyre::ensure!(
                manifest.update_sequence > state.last_update_sequence,
                "Rejected rollback/replay: manifest update_sequence ({}) must be strictly greater than last_update_sequence ({})",
                manifest.update_sequence,
                state.last_update_sequence
            );
            eyre::ensure!(
                manifest.build_unix_ms > state.last_build_unix_ms,
                "Rejected rollback/replay: manifest build_unix_ms ({}) must be strictly greater than last_build_unix_ms ({})",
                manifest.build_unix_ms,
                state.last_build_unix_ms
            );
        }
        Ok(())
    }

    /// Persist `state` atomically using a private staging file protected by `protect`.
    ///
    /// # Errors
    ///
    /// Returns an error if validation, reparse-point checks, staging, ACL protection,
    /// or atomic replacement fails.
    pub fn save_with_acl(
        &self,
        state: &AppliedUpdateState,
        protect: impl FnOnce(&Path) -> eyre::Result<()>,
    ) -> eyre::Result<()> {
        state.validate()?;
        verify_no_reparse_point_in_path(&self.path)?;
        self.path.ensure_parent_dir_exists()?;
        verify_no_reparse_point_in_path(&self.path)?;
        verify_not_reparse_point(&self.path)?;

        let parent = self
            .path
            .parent()
            .wrap_err_with(|| format!("Update state path {} has no parent", self.path.display()))?;
        let bytes = facet_json::to_vec_pretty(state)?;
        let mut staged = create_private_snapshot_with_affix(parent, ".update-state-", ".tmp")?;
        staged.as_file_mut().write_all(&bytes)?;
        staged.as_file().sync_all()?;
        protect(staged.path())?;
        staged.persist(&self.path).map_err(|error| {
            eyre::eyre!(
                "Failed atomically replacing update state {}: {}",
                self.path.display(),
                error.error
            )
        })?;
        Ok(())
    }

    /// Persist `state` atomically with `SYSTEM`/`Administrators`-only DACL protection.
    ///
    /// # Errors
    ///
    /// Returns an error if persistence or ACL hardening fails.
    pub fn save(&self, state: &AppliedUpdateState) -> eyre::Result<()> {
        self.save_with_acl(state, restrict_service_binary_path)
    }

    /// Build and persist a new [`AppliedUpdateState`] from a verified manifest and hash.
    ///
    /// # Errors
    ///
    /// Returns an error if the inputs are invalid or writing the state file fails.
    pub fn record_applied_with_acl(
        &self,
        manifest: &SignedUpdateManifest,
        applied_sha256: &str,
        applied_unix_ms: u64,
        protect: impl FnOnce(&Path) -> eyre::Result<()>,
    ) -> eyre::Result<AppliedUpdateState> {
        let state = AppliedUpdateState {
            schema_version: UPDATE_STATE_SCHEMA_VERSION,
            last_update_sequence: manifest.update_sequence,
            last_build_unix_ms: manifest.build_unix_ms,
            last_applied_sha256: normalize_sha256_hex(applied_sha256)?,
            last_git_revision: manifest.git_revision.clone(),
            last_applied_unix_ms: applied_unix_ms,
        };
        self.save_with_acl(&state, protect)?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateStateStore;
    use crate::machine::update::SignedUpdateManifest;
    use crate::machine::update::signed_update_manifest::SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION;

    fn manifest(update_sequence: u64, build_unix_ms: u64) -> SignedUpdateManifest {
        SignedUpdateManifest {
            schema_version: SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
            target_service: String::from("teamy-mft-daemon"),
            app_version: String::from("0.7.1"),
            git_revision: String::from("abc1234"),
            build_unix_ms,
            update_sequence,
            exe_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn monotonic_checks_reject_downgrades_and_replays() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let store = UpdateStateStore::new(temp_dir.path().join("update_state.json"));

        // Running build timestamp is enforced even before any state file exists.
        let _ = store
            .verify_monotonic(&manifest(1, 1000), 1000)
            .expect_err("equal build_unix_ms must be rejected");
        let _ = store
            .verify_monotonic(&manifest(1, 999), 1000)
            .expect_err("older build_unix_ms must be rejected");

        let first = manifest(10, 2000);
        store.verify_monotonic(&first, 1000)?;
        let recorded = store.record_applied_with_acl(&first, &"b".repeat(64), 2500, |_| Ok(()))?;
        assert_eq!(store.load()?, Some(recorded));

        // Replay of identical sequence or lower sequence fails even if build timestamp increases.
        let _ = store
            .verify_monotonic(&manifest(10, 3000), 1000)
            .expect_err("replayed update_sequence must be rejected");
        let _ = store
            .verify_monotonic(&manifest(9, 3000), 1000)
            .expect_err("lower update_sequence must be rejected");

        // Older or equal build timestamp fails even if sequence increases.
        let _ = store
            .verify_monotonic(&manifest(11, 2000), 1000)
            .expect_err("equal persisted build_unix_ms must be rejected");
        let _ = store
            .verify_monotonic(&manifest(11, 1999), 1000)
            .expect_err("older persisted build_unix_ms must be rejected");

        // Strictly newer sequence AND build timestamp passes.
        store.verify_monotonic(&manifest(11, 2001), 2000)?;
        Ok(())
    }
}
