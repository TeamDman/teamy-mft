#![allow(
    clippy::borrow_as_ptr,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_ptr_alignment,
    clippy::cast_sign_loss,
    clippy::undocumented_unsafe_blocks,
    reason = "Windows USN journal IOCTL interop requires raw pointer and integer conversion boilerplate"
)]

mod file_record_decode_outcome;
mod journal_cursor;
mod usn_event;
mod usn_read_batch;
mod volume_usn_journal_handle;

use crate::domain::DriveLetter;
pub use journal_cursor::JournalCursor;
pub use usn_event::UsnEvent;
pub use usn_read_batch::UsnReadBatch;
pub use volume_usn_journal_handle::VolumeUsnJournalHandle;
use windows::Win32::Foundation::ERROR_JOURNAL_NOT_ACTIVE;
use windows::Win32::Foundation::GetLastError;
pub use windows::Win32::System::Ioctl::USN_REASON_BASIC_INFO_CHANGE;
pub use windows::Win32::System::Ioctl::USN_REASON_CLOSE;
use windows::Win32::System::Ioctl::USN_REASON_COMPRESSION_CHANGE;
pub use windows::Win32::System::Ioctl::USN_REASON_DATA_EXTEND;
pub use windows::Win32::System::Ioctl::USN_REASON_DATA_OVERWRITE;
pub use windows::Win32::System::Ioctl::USN_REASON_DATA_TRUNCATION;
use windows::Win32::System::Ioctl::USN_REASON_DESIRED_STORAGE_CLASS_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_EA_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_ENCRYPTION_CHANGE;
pub use windows::Win32::System::Ioctl::USN_REASON_FILE_CREATE;
pub use windows::Win32::System::Ioctl::USN_REASON_FILE_DELETE;
pub use windows::Win32::System::Ioctl::USN_REASON_HARD_LINK_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_INDEXABLE_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_INTEGRITY_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_EXTEND;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_OVERWRITE;
use windows::Win32::System::Ioctl::USN_REASON_NAMED_DATA_TRUNCATION;
use windows::Win32::System::Ioctl::USN_REASON_OBJECT_ID_CHANGE;
pub use windows::Win32::System::Ioctl::USN_REASON_RENAME_NEW_NAME;
pub use windows::Win32::System::Ioctl::USN_REASON_RENAME_OLD_NAME;
use windows::Win32::System::Ioctl::USN_REASON_REPARSE_POINT_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_SECURITY_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_STREAM_CHANGE;
use windows::Win32::System::Ioctl::USN_REASON_TRANSACTED_CHANGE;

const RELEVANT_REASON_MASK: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_HARD_LINK_CHANGE
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_CLOSE
    | USN_REASON_DATA_OVERWRITE
    | USN_REASON_DATA_EXTEND
    | USN_REASON_DATA_TRUNCATION
    | USN_REASON_COMPRESSION_CHANGE
    | USN_REASON_EA_CHANGE
    | USN_REASON_ENCRYPTION_CHANGE
    | USN_REASON_INDEXABLE_CHANGE
    | USN_REASON_INTEGRITY_CHANGE
    | USN_REASON_NAMED_DATA_OVERWRITE
    | USN_REASON_NAMED_DATA_EXTEND
    | USN_REASON_NAMED_DATA_TRUNCATION
    | USN_REASON_OBJECT_ID_CHANGE
    | USN_REASON_REPARSE_POINT_CHANGE
    | USN_REASON_SECURITY_CHANGE
    | USN_REASON_STREAM_CHANGE
    | USN_REASON_TRANSACTED_CHANGE
    | USN_REASON_DESIRED_STORAGE_CLASS_CHANGE;

/// # Errors
///
/// Returns an error if the volume handle cannot be opened or journal metadata cannot be queried
/// for a reason other than an inactive journal.
pub fn query_journal_status(
    drive_letter: DriveLetter,
) -> eyre::Result<crate::daemon::UsnJournalStatus> {
    let journal = VolumeUsnJournalHandle::open(drive_letter)?;
    match journal.try_query_cursor_raw() {
        Ok(cursor) => Ok(crate::daemon::UsnJournalStatus {
            drive_letter,
            active: true,
            journal_id: Some(cursor.journal_id),
            first_usn: Some(cursor.first_usn),
            next_usn: Some(cursor.next_usn),
            lowest_valid_usn: Some(cursor.lowest_valid_usn),
            max_usn: Some(cursor.max_usn),
            inactive_reason: None,
        }),
        Err(error) => {
            if unsafe { GetLastError() } == ERROR_JOURNAL_NOT_ACTIVE {
                Ok(crate::daemon::UsnJournalStatus {
                    drive_letter,
                    active: false,
                    journal_id: None,
                    first_usn: None,
                    next_usn: None,
                    lowest_valid_usn: None,
                    max_usn: None,
                    inactive_reason: Some(String::from("The volume change journal is not active")),
                })
            } else {
                Err(error.into())
            }
        }
    }
}

/// # Errors
///
/// Returns an error if the volume handle cannot be opened, the journal cannot be created,
/// or the resulting journal metadata cannot be queried.
pub fn create_journal(
    drive_letter: DriveLetter,
    maximum_size: u64,
    allocation_delta: u64,
) -> eyre::Result<crate::daemon::UsnJournalStatus> {
    let journal = VolumeUsnJournalHandle::open_writable(drive_letter)?;
    journal.create_journal(maximum_size, allocation_delta)?;
    query_journal_status(drive_letter)
}

#[cfg(test)]
mod tests;
