#![allow(
    clippy::borrow_as_ptr,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_ptr_alignment,
    clippy::cast_sign_loss,
    clippy::undocumented_unsafe_blocks,
    reason = "Windows USN journal IOCTL interop requires raw pointer and integer conversion boilerplate"
)]

use super::JournalCursor;
use super::RELEVANT_REASON_MASK;
use super::UsnReadBatch;
use crate::cli::RecoveryCommand;
use crate::domain::DriveLetter;
use crate::mft::mft_record_reference::MftRecordReference;
use crate::search_index::IndexedFileRecord;
use crate::windows_utils::string::EasyPCWSTR;
use eyre::Context;
use std::sync::OnceLock;
use teamy_cancellation::CancellationScope;
use tracing::debug;
use tracing::debug_span;
use tracing::instrument;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::Foundation::ERROR_HANDLE_EOF;
use windows::Win32::Foundation::ERROR_JOURNAL_NOT_ACTIVE;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::CreateFileW;
use windows::Win32::Storage::FileSystem::FILE_CREATION_DISPOSITION;
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::FILE_GENERIC_READ;
use windows::Win32::Storage::FileSystem::FILE_GENERIC_WRITE;
use windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows::Win32::Storage::FileSystem::FILE_SHARE_MODE;
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
use windows::Win32::Storage::FileSystem::OPEN_EXISTING;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::CREATE_USN_JOURNAL_DATA;
use windows::Win32::System::Ioctl::FSCTL_CREATE_USN_JOURNAL;
use windows::Win32::System::Ioctl::FSCTL_GET_NTFS_FILE_RECORD;
use windows::Win32::System::Ioctl::FSCTL_GET_NTFS_VOLUME_DATA;
use windows::Win32::System::Ioctl::FSCTL_QUERY_USN_JOURNAL;
use windows::Win32::System::Ioctl::FSCTL_READ_USN_JOURNAL;
use windows::Win32::System::Ioctl::NTFS_FILE_RECORD_INPUT_BUFFER;
use windows::Win32::System::Ioctl::NTFS_FILE_RECORD_OUTPUT_BUFFER;
use windows::Win32::System::Ioctl::NTFS_VOLUME_DATA_BUFFER;
use windows::Win32::System::Ioctl::READ_USN_JOURNAL_DATA_V1;
use windows::Win32::System::Ioctl::USN_JOURNAL_DATA_V0;
use windows::core::Owned;

const JOURNAL_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_NTFS_FILE_RECORD_BYTES: usize = 1024 * 1024;

/// Owns a volume handle used for journal reads and targeted NTFS record reconciliation.
/// File references passed to it include the sequence number so reused records are rejected.
#[derive(Debug)]
pub struct VolumeUsnJournalHandle {
    drive_letter: DriveLetter,
    handle: Owned<HANDLE>,
    file_record_bytes: OnceLock<usize>,
}

impl VolumeUsnJournalHandle {
    /// # Errors
    ///
    /// Returns an error if the NTFS volume handle cannot be opened.
    #[instrument(level = "debug")]
    pub fn open(drive_letter: DriveLetter) -> eyre::Result<Self> {
        Self::open_with_access(drive_letter, FILE_GENERIC_READ.0)
    }

    /// # Errors
    ///
    /// Returns an error if the NTFS volume handle cannot be opened for journal mutation.
    #[instrument(level = "debug")]
    pub fn open_writable(drive_letter: DriveLetter) -> eyre::Result<Self> {
        Self::open_with_access(drive_letter, FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0)
    }

    fn open_with_access(drive_letter: DriveLetter, desired_access: u32) -> eyre::Result<Self> {
        let volume_path = format!(r"\\.\{drive_letter}:");
        let volume_path_wide = volume_path.easy_pcwstr()?;
        let handle = unsafe {
            CreateFileW(
                volume_path_wide.as_ref(),
                desired_access,
                FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0),
                None,
                FILE_CREATION_DISPOSITION(OPEN_EXISTING.0),
                FILE_FLAGS_AND_ATTRIBUTES::default(),
                None,
            )
        }
        .wrap_err_with(|| format!("Failed opening NTFS volume handle for {volume_path}"))?;
        let handle = unsafe { Owned::new(handle) };

        debug!(
            drive = %drive_letter,
            volume_path,
            desired_access,
            "Opened USN journal volume handle"
        );
        Ok(Self {
            drive_letter,
            handle,
            file_record_bytes: OnceLock::new(),
        })
    }

    /// Identify the formatted volume independently of its current drive letter.
    ///
    /// # Errors
    ///
    /// Returns an error if Windows cannot query this open volume's serial number.
    pub fn volume_serial_number(&self) -> eyre::Result<u32> {
        let mut serial_number = 0;
        unsafe {
            GetVolumeInformationByHandleW(
                *self.handle,
                None,
                Some(&mut serial_number),
                None,
                None,
                None,
            )
        }
        .wrap_err_with(|| format!("Failed querying volume identity for {}", self.drive_letter))?;
        Ok(serial_number)
    }

    /// Read all resident filename links for one current NTFS file identity.
    ///
    /// Missing/deleted records and record-number reuse return `None`; journal
    /// deletion events retain the historical links already present in the graph.
    ///
    /// # Errors
    ///
    /// Returns an error for failed native reads, invalid output bounds or records
    /// whose complete filename links cannot be decoded safely.
    pub fn read_file_record(&self, frn: u64) -> eyre::Result<Option<IndexedFileRecord>> {
        let record_bytes = if let Some(&length) = self.file_record_bytes.get() {
            length
        } else {
            let mut volume = NTFS_VOLUME_DATA_BUFFER::default();
            let mut returned = 0;
            unsafe {
                DeviceIoControl(
                    *self.handle,
                    FSCTL_GET_NTFS_VOLUME_DATA,
                    None,
                    0,
                    Some(std::ptr::from_mut(&mut volume).cast()),
                    u32::try_from(size_of::<NTFS_VOLUME_DATA_BUFFER>())?,
                    Some(&mut returned),
                    None,
                )
            }
            .wrap_err_with(|| {
                format!("Failed reading NTFS record size for {}", self.drive_letter)
            })?;
            eyre::ensure!(
                usize::try_from(returned)? >= size_of::<NTFS_VOLUME_DATA_BUFFER>(),
                "Truncated NTFS volume data response"
            );
            let length = usize::try_from(volume.BytesPerFileRecordSegment)?;
            eyre::ensure!(
                (0x30..=MAX_NTFS_FILE_RECORD_BYTES).contains(&length),
                "Unsupported NTFS file record size {length}"
            );
            let _ = self.file_record_bytes.set(length);
            length
        };
        let mut input = NTFS_FILE_RECORD_INPUT_BUFFER {
            FileReferenceNumber: i64::try_from(frn & MftRecordReference::RECORD_NUMBER_MASK)?,
        };
        // Win32 requires sizeof(output) + record_size - 1 for its trailing array.
        let output_length = size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>()
            .checked_add(record_bytes)
            .and_then(|length| length.checked_sub(1))
            .ok_or_else(|| eyre::eyre!("NTFS file record buffer size overflow"))?;
        let mut output = vec![0_u8; output_length];
        let mut returned = 0;
        let result = unsafe {
            DeviceIoControl(
                *self.handle,
                FSCTL_GET_NTFS_FILE_RECORD,
                Some(std::ptr::from_mut(&mut input).cast()),
                u32::try_from(size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>())?,
                Some(output.as_mut_ptr().cast()),
                u32::try_from(output.len())?,
                Some(&mut returned),
                None,
            )
        };
        if let Err(error) = result {
            if [
                ERROR_FILE_NOT_FOUND.to_hresult(),
                ERROR_HANDLE_EOF.to_hresult(),
            ]
            .contains(&error.code())
            {
                return Ok(None);
            }
            return Err(error).wrap_err_with(|| {
                format!(
                    "Failed reading NTFS file identity {frn} on {}",
                    self.drive_letter
                )
            });
        }
        let returned = usize::try_from(returned)?;
        eyre::ensure!(
            returned <= output.len(),
            "NTFS file record response exceeds output buffer"
        );
        Self::decode_file_record_output(frn, &output[..returned])
    }

    /// # Errors
    ///
    /// Returns an error if the USN journal cannot be created or resized.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter, maximum_size, allocation_delta))]
    pub fn create_journal(&self, maximum_size: u64, allocation_delta: u64) -> eyre::Result<()> {
        let input = CREATE_USN_JOURNAL_DATA {
            MaximumSize: maximum_size,
            AllocationDelta: allocation_delta,
        };
        let mut bytes_returned = 0u32;
        unsafe {
            DeviceIoControl(
                *self.handle,
                FSCTL_CREATE_USN_JOURNAL,
                Some(std::ptr::from_ref(&input).cast()),
                size_of::<CREATE_USN_JOURNAL_DATA>() as u32,
                None,
                0,
                Some(&mut bytes_returned),
                None,
            )
        }
        .wrap_err_with(|| {
            format!(
                "Failed creating USN journal for {} with maximum_size={} allocation_delta={}",
                self.drive_letter, maximum_size, allocation_delta
            )
        })?;
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if the current journal metadata cannot be queried.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter))]
    pub fn query_cursor(&self) -> eyre::Result<JournalCursor> {
        match self.try_query_cursor_raw() {
            Ok(cursor) => Ok(cursor),
            Err(error) => {
                let last_error = unsafe { GetLastError() };
                if last_error == ERROR_JOURNAL_NOT_ACTIVE {
                    eyre::bail!(
                        "The volume change journal is not active for drive {}. Run `{}` to enable it.",
                        self.drive_letter,
                        RecoveryCommand::CreateUsnJournal(self.drive_letter).render()?
                    );
                }
                Err(eyre::eyre!(
                    "Failed querying USN journal metadata for {}. \
This usually means the volume does not expose an NTFS USN journal or the volume handle was opened with incompatible rights: {error}",
                    self.drive_letter,
                ))
            }
        }
    }

    pub(super) fn try_query_cursor_raw(&self) -> Result<JournalCursor, windows::core::Error> {
        let mut output = USN_JOURNAL_DATA_V0::default();
        let mut bytes_returned = 0u32;
        unsafe {
            DeviceIoControl(
                *self.handle,
                FSCTL_QUERY_USN_JOURNAL,
                None,
                0,
                Some(std::ptr::from_mut(&mut output).cast()),
                size_of::<USN_JOURNAL_DATA_V0>() as u32,
                Some(&mut bytes_returned),
                None,
            )
        }?;

        Ok(JournalCursor {
            journal_id: output.UsnJournalID,
            first_usn: output.FirstUsn as u64,
            next_usn: output.NextUsn as u64,
            lowest_valid_usn: output.LowestValidUsn as u64,
            max_usn: output.MaxUsn as u64,
        })
    }

    /// # Errors
    ///
    /// Returns an error if reading or decoding the USN journal fails, or cancellation is requested.
    #[instrument(level = "debug", skip_all, fields(drive = %self.drive_letter, start_usn))]
    /// # Panics
    ///
    /// Panics if the configured journal read buffer length cannot fit in the
    /// Win32 `u32` length field, which would indicate a fundamentally unsupported build target.
    pub fn read_available_since(
        &self,
        start_usn: u64,
        journal_id: u64,
        cancel: &CancellationScope,
    ) -> eyre::Result<UsnReadBatch> {
        let cursor = self.query_cursor()?;
        eyre::ensure!(
            cursor.journal_id == journal_id,
            "USN journal identity changed before replay"
        );
        eyre::ensure!(
            start_usn >= cursor.first_usn.max(cursor.lowest_valid_usn)
                && start_usn <= cursor.next_usn,
            "Saved USN {start_usn} is outside the current journal window {}..{}",
            cursor.first_usn.max(cursor.lowest_valid_usn),
            cursor.next_usn
        );
        // Capture one tail: ongoing filesystem activity belongs to the next replay.
        let end_usn = cursor.next_usn;
        let mut next_usn = start_usn;
        let mut events = Vec::new();
        let mut iteration = 0usize;

        while next_usn < end_usn {
            if cancel.is_cancelled() {
                eyre::bail!(
                    "Cancelled reading USN journal for drive {} from USN {}",
                    self.drive_letter,
                    next_usn
                );
            }
            let _span = debug_span!(
                "read_usn_iteration",
                drive = %self.drive_letter,
                iteration,
                next_usn
            )
            .entered();
            iteration += 1;

            let mut read_input = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: i64::try_from(next_usn)?,
                ReasonMask: RELEVANT_REASON_MASK,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: journal_id,
                MinMajorVersion: 2,
                MaxMajorVersion: 3,
            };
            let mut buffer = vec![0u8; JOURNAL_BUFFER_BYTES];
            let mut bytes_returned = 0u32;
            unsafe {
                DeviceIoControl(
                    *self.handle,
                    FSCTL_READ_USN_JOURNAL,
                    Some(std::ptr::from_mut(&mut read_input).cast()),
                    size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                    Some(buffer.as_mut_ptr().cast()),
                    buffer.len().try_into().expect("journal buffer fits in u32"),
                    Some(&mut bytes_returned),
                    None,
                )
            }
            .wrap_err_with(|| {
                format!(
                    "Failed reading USN journal for drive {} from USN {}",
                    self.drive_letter, next_usn
                )
            })?;

            let bytes_returned = usize::try_from(bytes_returned)?;
            eyre::ensure!(
                bytes_returned <= buffer.len(),
                "USN response exceeds output buffer"
            );
            let batch =
                UsnReadBatch::from_buffer(&buffer[..bytes_returned], next_usn..end_usn, cancel)?;
            events.extend(batch.events);
            next_usn = batch.next_usn;
        }

        debug!(
            drive = %self.drive_letter,
            event_count = events.len(),
            next_usn,
            "Read available USN journal events"
        );
        Ok(UsnReadBatch { next_usn, events })
    }
}

impl VolumeUsnJournalHandle {
    pub(super) fn decode_file_record_output(
        requested_frn: u64,
        bytes: &[u8],
    ) -> eyre::Result<Option<IndexedFileRecord>> {
        let record_offset = std::mem::offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
        eyre::ensure!(
            bytes.len() >= record_offset,
            "Truncated NTFS file record response header"
        );
        let returned_frn = u64::from_le_bytes(bytes[..8].try_into()?);
        let requested_ordinal = requested_frn & MftRecordReference::RECORD_NUMBER_MASK;
        let returned_ordinal = returned_frn & MftRecordReference::RECORD_NUMBER_MASK;
        // This IOCTL enumerates downward and can return a different in-use record.
        if returned_ordinal < requested_ordinal {
            return Ok(None);
        }
        eyre::ensure!(
            returned_ordinal == requested_ordinal,
            "NTFS returned a later file ordinal than requested"
        );
        let record_length = usize::try_from(u32::from_le_bytes(bytes[8..12].try_into()?))?;
        let record_end = record_offset
            .checked_add(record_length)
            .ok_or_else(|| eyre::eyre!("NTFS file record output length overflow"))?;
        let record_bytes = bytes
            .get(record_offset..record_end)
            .ok_or_else(|| eyre::eyre!("Truncated NTFS file record response payload"))?;
        let (current_frn, record) = IndexedFileRecord::from_record_bytes(record_bytes)?;
        if current_frn != requested_frn {
            return Ok(None);
        }
        Ok(Some(record))
    }
}
