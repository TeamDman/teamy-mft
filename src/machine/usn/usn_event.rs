#![allow(
    clippy::borrow_as_ptr,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_ptr_alignment,
    clippy::cast_sign_loss,
    clippy::undocumented_unsafe_blocks,
    reason = "Windows USN journal IOCTL interop requires raw pointer and integer conversion boilerplate"
)]

use crate::mft::filetime_to_unix_ms;
use eyre::Context;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows::Win32::System::Ioctl::USN_REASON_BASIC_INFO_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_CLOSE;
use windows::Win32::System::Ioctl::USN_REASON_COMPRESSION_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_DATA_EXTEND;
use windows::Win32::System::Ioctl::USN_REASON_DATA_OVERWRITE;
use windows::Win32::System::Ioctl::USN_REASON_DATA_TRUNCATION;
use windows::Win32::System::Ioctl::USN_REASON_DESIRED_STORAGE_CLASS_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_EA_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_ENCRYPTION_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_FILE_CREATE;
use windows::Win32::System::Ioctl::USN_REASON_FILE_DELETE;
use windows::Win32::System::Ioctl::USN_REASON_HARD_LINK_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_INDEXABLE_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_INTEGRITY_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_EXTEND;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_OVERWRITE;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_TRUNCATION;
use windows::Win32::System::Ioctl::USN_REASON_OBJECT_ID_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_RENAME_NEW_NAME;
use windows::Win32::System::Ioctl::USN_REASON_RENAME_OLD_NAME;
use windows::Win32::System::Ioctl::USN_REASON_REPARSE_POINT_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_SECURITY_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_STREAM_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_TRANSACTED_CHANGE;
use windows::Win32::System::Ioctl::USN_RECORD_V2;
use windows::Win32::System::Ioctl::USN_RECORD_V3;

/// A decoded journal record, retaining full file and parent references (including sequence).
/// A reason mask can combine several changes and does not always identify one link operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnEvent {
    /// File record number together with its reuse sequence number.
    pub frn: u64,
    /// Full reference of the directory containing the event's name.
    pub parent_frn: u64,
    /// Byte position of this record in the journal.
    pub usn: u64,
    /// NTFS reason bits, which can accumulate several changes before close.
    pub reason: u32,
    /// File attribute bits captured with this event, including directory identity.
    pub file_attributes: u32,
    /// Journal record timestamp converted from Windows FILETIME to Unix milliseconds, if present.
    pub timestamp_unix_ms: Option<i64>,
    /// One filename component, not a resolved path or complete hard-link set.
    pub name: String,
}

impl UsnEvent {
    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.file_attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }

    #[must_use]
    pub fn affects_topology(&self) -> bool {
        self.reason
            & (USN_REASON_FILE_CREATE
                | USN_REASON_FILE_DELETE
                | USN_REASON_RENAME_OLD_NAME
                | USN_REASON_RENAME_NEW_NAME
                | USN_REASON_HARD_LINK_CHANGE)
            != 0
    }

    /// Whether this event updates tracked file timestamps or data size metadata.
    #[must_use]
    pub fn affects_metadata(&self) -> bool {
        self.reason
            & (USN_REASON_DATA_OVERWRITE
                | USN_REASON_DATA_EXTEND
                | USN_REASON_DATA_TRUNCATION
                | USN_REASON_BASIC_INFO_CHANGE
                | USN_REASON_CLOSE)
            != 0
    }

    /// Whether a closed data mutation should reconcile logical file size and mtime from the MFT.
    #[must_use]
    pub fn should_reconcile_metadata(&self) -> bool {
        !self.is_directory()
            && self.reason & USN_REASON_CLOSE != 0
            && self.reason
                & (USN_REASON_DATA_OVERWRITE | USN_REASON_DATA_EXTEND | USN_REASON_DATA_TRUNCATION)
                != 0
    }

    #[must_use]
    pub fn requires_record_reconciliation(&self) -> bool {
        let rename_reasons = USN_REASON_RENAME_OLD_NAME | USN_REASON_RENAME_NEW_NAME;
        self.reason & USN_REASON_HARD_LINK_CHANGE != 0
            || self.reason & rename_reasons == rename_reasons
    }

    #[must_use]
    pub fn reason_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        for (mask, name) in [
            (USN_REASON_FILE_CREATE, "file-create"),
            (USN_REASON_FILE_DELETE, "file-delete"),
            (USN_REASON_RENAME_OLD_NAME, "rename-old-name"),
            (USN_REASON_RENAME_NEW_NAME, "rename-new-name"),
            (USN_REASON_HARD_LINK_CHANGE, "hard-link-change"),
            (USN_REASON_BASIC_INFO_CHANGE, "basic-info-change"),
            (USN_REASON_CLOSE, "close"),
            (USN_REASON_DATA_OVERWRITE, "data-overwrite"),
            (USN_REASON_DATA_EXTEND, "data-extend"),
            (USN_REASON_DATA_TRUNCATION, "data-truncation"),
            (USN_REASON_COMPRESSION_CHANGE, "compression-change"),
            (USN_REASON_EA_CHANGE, "ea-change"),
            (USN_REASON_ENCRYPTION_CHANGE, "encryption-change"),
            (USN_REASON_INDEXABLE_CHANGE, "indexable-change"),
            (USN_REASON_INTEGRITY_CHANGE, "integrity-change"),
            (USN_REASON_NAMED_DATA_OVERWRITE, "named-data-overwrite"),
            (USN_REASON_NAMED_DATA_EXTEND, "named-data-extend"),
            (USN_REASON_NAMED_DATA_TRUNCATION, "named-data-truncation"),
            (USN_REASON_OBJECT_ID_CHANGE, "object-id-change"),
            (USN_REASON_REPARSE_POINT_CHANGE, "reparse-point-change"),
            (USN_REASON_SECURITY_CHANGE, "security-change"),
            (USN_REASON_STREAM_CHANGE, "stream-change"),
            (USN_REASON_TRANSACTED_CHANGE, "transacted-change"),
            (
                USN_REASON_DESIRED_STORAGE_CLASS_CHANGE,
                "desired-storage-class-change",
            ),
        ] {
            if self.reason & mask != 0 {
                names.push(name);
            }
        }
        names
    }
}

impl UsnEvent {
    pub(super) fn from_record_v2(record_bytes: &[u8]) -> eyre::Result<UsnEvent> {
        eyre::ensure!(
            record_bytes.len() >= size_of::<USN_RECORD_V2>(),
            "Truncated USN v2 record"
        );
        let record = unsafe {
            record_bytes
                .as_ptr()
                .cast::<USN_RECORD_V2>()
                .read_unaligned()
        };
        Ok(UsnEvent {
            frn: record.FileReferenceNumber,
            parent_frn: record.ParentFileReferenceNumber,
            usn: u64::try_from(record.Usn)?,
            reason: record.Reason,
            file_attributes: record.FileAttributes,
            timestamp_unix_ms: u64::try_from(record.TimeStamp)
                .ok()
                .and_then(filetime_to_unix_ms),
            name: Self::decode_name(
                record_bytes,
                record.FileNameOffset as usize,
                record.FileNameLength as usize,
            )?,
        })
    }

    pub(super) fn from_record_v3(record_bytes: &[u8]) -> eyre::Result<UsnEvent> {
        eyre::ensure!(
            record_bytes.len() >= size_of::<USN_RECORD_V3>(),
            "Truncated USN v3 record"
        );
        let record = unsafe {
            record_bytes
                .as_ptr()
                .cast::<USN_RECORD_V3>()
                .read_unaligned()
        };
        eyre::ensure!(
            record.FileReferenceNumber.Identifier[8..]
                .iter()
                .all(|&byte| byte == 0)
                && record.ParentFileReferenceNumber.Identifier[8..]
                    .iter()
                    .all(|&byte| byte == 0),
            "USN v3 identity exceeds the persisted NTFS 64-bit reference format"
        );
        Ok(UsnEvent {
            frn: Self::low_u64_from_file_id(record.FileReferenceNumber.Identifier),
            parent_frn: Self::low_u64_from_file_id(record.ParentFileReferenceNumber.Identifier),
            usn: u64::try_from(record.Usn)?,
            reason: record.Reason,
            file_attributes: record.FileAttributes,
            timestamp_unix_ms: u64::try_from(record.TimeStamp)
                .ok()
                .and_then(filetime_to_unix_ms),
            name: Self::decode_name(
                record_bytes,
                record.FileNameOffset as usize,
                record.FileNameLength as usize,
            )?,
        })
    }

    pub(super) fn low_u64_from_file_id(identifier: [u8; 16]) -> u64 {
        u64::from_le_bytes(
            identifier[..8]
                .try_into()
                .expect("FILE_ID_128 prefix is always 8 bytes"),
        )
    }

    pub(super) fn decode_name(
        record_bytes: &[u8],
        name_offset: usize,
        name_len_bytes: usize,
    ) -> eyre::Result<String> {
        let name_end = name_offset
            .checked_add(name_len_bytes)
            .ok_or_else(|| eyre::eyre!("USN record name length overflow"))?;
        if name_end > record_bytes.len() || !name_len_bytes.is_multiple_of(2) {
            eyre::bail!(
                "Corrupt USN record name payload: offset={} len={} record_len={}",
                name_offset,
                name_len_bytes,
                record_bytes.len()
            );
        }

        let units = record_bytes[name_offset..name_end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect::<Vec<_>>();
        String::from_utf16(&units).wrap_err("USN record filename was not valid UTF-16")
    }
}
