use crate::windows_utils::string::EasyPCWSTR;
use eyre::Context;
use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

/// Query free disk space in bytes available to the calling user on the volume hosting `path`.
///
/// Uses `GetDiskFreeSpaceExW` and returns `lpFreeBytesAvailableToCaller`, which respects
/// per-user NTFS disk quotas when configured.
///
/// # Errors
///
/// Returns an error if `path` cannot be converted to UTF-16 or if `GetDiskFreeSpaceExW` fails.
pub fn available_disk_bytes(path: &Path) -> eyre::Result<u64> {
    // Microsoft Learn documents that UNC directory names passed to GetDiskFreeSpaceExW
    // must include a trailing backslash.
    let query_path = if let Some(text) = path.to_str()
        && text.starts_with(r"\\")
        && !text.starts_with(r"\\?\")
        && !text.ends_with('\\')
    {
        Cow::Owned(PathBuf::from(format!(r"{text}\")))
    } else {
        Cow::Borrowed(path)
    };
    let wide = query_path.as_ref().easy_pcwstr()?;
    let mut free_bytes_available_to_caller = 0u64;
    // SAFETY: `wide` owns a valid null-terminated UTF-16 path and
    // `free_bytes_available_to_caller` is a valid writable `u64` output slot.
    unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ref(),
            Some(&raw mut free_bytes_available_to_caller),
            None,
            None,
        )
    }
    .wrap_err_with(|| {
        format!(
            "Failed querying available disk space for {}",
            path.display()
        )
    })?;
    Ok(free_bytes_available_to_caller)
}

#[cfg(test)]
mod tests {
    use super::available_disk_bytes;

    #[test]
    fn available_disk_bytes_reports_positive_space_for_temp_dir() -> eyre::Result<()> {
        let available = available_disk_bytes(&std::env::temp_dir())?;
        assert!(available > 0, "expected positive free space for temp dir");
        Ok(())
    }
}
