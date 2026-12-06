use directories::BaseDirs;
use eyre::ContextCompat;
use std::fs;
use std::ops::Deref;
use std::path::Path;
use std::path::PathBuf;

pub const USER_PREFERENCES_FILE_NAME: &str = "user_preferences.json";

#[derive(Debug)]
pub struct ConfigDirPath {
    path: PathBuf,
}
impl ConfigDirPath {
    /// Create a `ConfigDirPath` under the current user's roaming `AppData` directory.
    ///
    /// This location is writable without elevation. The privileged daemon must never
    /// consult it for filesystem write targets.
    ///
    /// # Errors
    ///
    /// Returns an error if the user's base directories cannot be determined.
    pub fn new() -> eyre::Result<Self> {
        Ok(Self {
            path: BaseDirs::new()
                .wrap_err("Could not determine user base directories")?
                .config_dir()
                .join("teamy_mft"),
        })
    }
}
impl Deref for ConfigDirPath {
    type Target = PathBuf;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}
impl AsRef<Path> for ConfigDirPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// Per-user preferences that never require elevation.
///
/// The privileged daemon must not use this file to choose filesystem write
/// targets; machine-wide settings belong in the admin-protected machine config.
///
/// # Errors
///
/// Returns an error if the user's roaming `AppData` directory cannot be determined.
pub fn user_preferences_path() -> eyre::Result<PathBuf> {
    Ok(ConfigDirPath::new()?.join(USER_PREFERENCES_FILE_NAME))
}

// Extension trait to ensure the parent directory of a path exists (useful for file paths)
pub trait EnsureParentDirExists {
    /// Ensure the parent directory exists, creating it if necessary.
    ///
    /// # Errors
    ///
    /// Returns an error if creating the parent directory fails.
    fn ensure_parent_dir_exists(&self) -> eyre::Result<()>;
}
impl<T: AsRef<Path>> EnsureParentDirExists for T {
    /// Ensure the parent directory exists, creating it if needed.
    ///
    /// # Errors
    ///
    /// Returns an error if creating the parent directory fails.
    fn ensure_parent_dir_exists(&self) -> eyre::Result<()> {
        if let Some(parent) = self.as_ref().parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::USER_PREFERENCES_FILE_NAME;
    use super::user_preferences_path;

    #[test]
    fn user_preferences_live_under_roaming_appdata() -> eyre::Result<()> {
        let path = user_preferences_path()?;
        assert_eq!(
            path.file_name().and_then(std::ffi::OsStr::to_str),
            Some(USER_PREFERENCES_FILE_NAME)
        );
        assert_eq!(
            path.parent().and_then(std::path::Path::file_name),
            Some(std::ffi::OsStr::new("teamy_mft"))
        );
        assert!(
            !path
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("programdata")
        );
        Ok(())
    }
}
