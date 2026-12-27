use std::path::Path;

/// Removes a staged temporary file on drop unless disarmed after atomic replacement.
#[derive(Debug)]
pub(super) struct StagedTempFileGuard<'a> {
    path: Option<&'a Path>,
}

impl<'a> StagedTempFileGuard<'a> {
    #[must_use]
    pub(super) fn new(path: &'a Path) -> Self {
        Self { path: Some(path) }
    }

    pub(super) fn disarm(mut self) {
        self.path = None;
    }
}

impl Drop for StagedTempFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}
