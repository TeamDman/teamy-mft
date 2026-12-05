use std::fs::File;
use std::os::windows::io::AsRawHandle;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows::Win32::Storage::FileSystem::GetFileInformationByHandle;

/// File identity and metadata used to notice replacement of a published overlay.
///
/// File ID distinguishes atomic replacements even when length and modification time
/// happen to match. This is a change detector for cooperating writers, not a content hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PublishedIndexFileRevision {
    /// Volume that owns the file ID.
    volume_serial_number: u32,
    /// Windows file index assembled from its high and low words.
    file_id: u64,
    /// File length in bytes.
    length: u64,
    /// Raw Windows FILETIME value for the last write.
    last_write: u64,
}

impl PublishedIndexFileRevision {
    pub(super) fn from_file(file: &File) -> eyre::Result<Self> {
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` keeps its borrowed handle open and `information` is a
        // writable output buffer of the exact size required by Win32.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &raw mut information) }?;
        Ok(Self {
            volume_serial_number: information.dwVolumeSerialNumber,
            file_id: (u64::from(information.nFileIndexHigh) << 32)
                | u64::from(information.nFileIndexLow),
            length: (u64::from(information.nFileSizeHigh) << 32)
                | u64::from(information.nFileSizeLow),
            last_write: (u64::from(information.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(information.ftLastWriteTime.dwLowDateTime),
        })
    }
}
