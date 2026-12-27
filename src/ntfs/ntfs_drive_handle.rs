use eyre::Context;
use eyre::eyre;
use std::ops::Deref;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::FSCTL_GET_NTFS_VOLUME_DATA;
use windows::Win32::System::Ioctl::NTFS_VOLUME_DATA_BUFFER;
use windows::core::Owned;

#[derive(Debug)]
pub struct NtfsDriveHandle {
    pub handle: Owned<HANDLE>,
}
impl NtfsDriveHandle {
    /// Ensure the provided handle points to an NTFS volume.
    ///
    /// # Errors
    ///
    /// Returns an error if the device control call indicates the volume is not NTFS.
    pub fn try_new(drive_handle: Owned<HANDLE>) -> eyre::Result<Self> {
        let _volume_data = query_ntfs_volume_data(*drive_handle)?;
        Ok(NtfsDriveHandle {
            handle: drive_handle,
        })
    }
    #[must_use]
    pub fn new_unchecked(drive_handle: Owned<HANDLE>) -> Self {
        NtfsDriveHandle {
            handle: drive_handle,
        }
    }

    /// Query NTFS volume metadata (`FSCTL_GET_NTFS_VOLUME_DATA`) for this handle.
    ///
    /// # Errors
    ///
    /// Returns an error if `FSCTL_GET_NTFS_VOLUME_DATA` fails or returns a truncated response.
    pub fn query_volume_data(&self) -> eyre::Result<NTFS_VOLUME_DATA_BUFFER> {
        query_ntfs_volume_data(*self.handle)
    }

    /// Query the valid byte length of `$MFT` (`MftValidDataLength`) for this volume.
    ///
    /// # Errors
    ///
    /// Returns an error if volume metadata cannot be queried or reports a negative length.
    pub fn mft_valid_data_length(&self) -> eyre::Result<u64> {
        let volume_data = self.query_volume_data()?;
        u64::try_from(volume_data.MftValidDataLength).wrap_err_with(|| {
            format!(
                "NTFS volume reported negative MftValidDataLength ({})",
                volume_data.MftValidDataLength
            )
        })
    }
}
impl TryFrom<Owned<HANDLE>> for NtfsDriveHandle {
    type Error = eyre::Report;

    fn try_from(drive_handle: Owned<HANDLE>) -> Result<Self, Self::Error> {
        Self::try_new(drive_handle)
    }
}
impl Deref for NtfsDriveHandle {
    type Target = Owned<HANDLE>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}
impl AsRef<HANDLE> for NtfsDriveHandle {
    fn as_ref(&self) -> &HANDLE {
        &self.handle
    }
}

/// Query NTFS volume metadata (`FSCTL_GET_NTFS_VOLUME_DATA`) and validate the volume is NTFS.
///
/// # Errors
///
/// Returns an error if `FSCTL_GET_NTFS_VOLUME_DATA` fails or returns fewer bytes than
/// `NTFS_VOLUME_DATA_BUFFER`.
pub(crate) fn query_ntfs_volume_data(
    drive_handle: HANDLE,
) -> eyre::Result<NTFS_VOLUME_DATA_BUFFER> {
    let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    let buffer_size = u32::try_from(std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>())?;

    // SAFETY: DeviceIoControl requires valid pointers and buffer sizes. The provided struct
    // is stack-allocated, properly aligned, and `buffer_size` matches its size.
    let result = unsafe {
        DeviceIoControl(
            drive_handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some((&raw mut volume_data).cast::<std::ffi::c_void>()),
            buffer_size,
            Some(&raw mut bytes_returned),
            None,
        )
    };
    result.wrap_err(eyre!(
        "Drive does not appear to be using NTFS filesystem. FSCTL_GET_NTFS_VOLUME_DATA failed. MFT dumping is only supported on NTFS volumes."
    ))?;
    eyre::ensure!(
        usize::try_from(bytes_returned)? >= std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>(),
        "Truncated NTFS volume data response: expected at least {} bytes, got {bytes_returned}",
        std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>(),
    );
    Ok(volume_data)
}
