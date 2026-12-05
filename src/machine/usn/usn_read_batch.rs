use super::UsnEvent;
use std::ops::Range;
use teamy_cancellation::CancellationScope;

/// Decoded events within one requested journal window and the next unread byte position.
/// Publishing that position requires publishing all corresponding graph changes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnReadBatch {
    /// Next unread position, capped at the tail captured before this batch was read.
    pub next_usn: u64,
    /// Events from the requested half-open journal window, in read order.
    pub events: Vec<UsnEvent>,
}

impl UsnReadBatch {
    pub(super) fn from_buffer(
        bytes: &[u8],
        window: Range<u64>,
        cancel: &CancellationScope,
    ) -> eyre::Result<Self> {
        eyre::ensure!(bytes.len() >= 8, "Truncated USN journal cursor prefix");
        let advanced = u64::from_le_bytes(bytes[..8].try_into()?);
        eyre::ensure!(
            i64::try_from(advanced).is_ok(),
            "Invalid negative USN journal cursor"
        );
        eyre::ensure!(
            advanced > window.start,
            "USN journal read did not advance from {} (returned {advanced})",
            window.start
        );
        let mut events = Vec::new();
        let bytes = &bytes[size_of::<u64>()..];
        let mut offset = 0usize;
        while offset < bytes.len() {
            eyre::ensure!(bytes.len() - offset >= 8, "Truncated USN record prefix");
            if cancel.is_cancelled() {
                eyre::bail!("Cancelled parsing USN journal records");
            }
            let record_length = u32::from_le_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("record length prefix fits"),
            ) as usize;
            if record_length < 8 || record_length > bytes.len() - offset {
                eyre::bail!(
                    "Corrupt USN journal buffer: invalid record length {} at offset {}",
                    record_length,
                    offset
                );
            }

            let major_version =
                u16::from_le_bytes(bytes[offset + 4..offset + 6].try_into().expect("u16 slice"));
            let event = match major_version {
                2 => UsnEvent::from_record_v2(&bytes[offset..offset + record_length])?,
                3 => UsnEvent::from_record_v3(&bytes[offset..offset + record_length])?,
                _ => {
                    return Err(eyre::eyre!(
                        "Unsupported USN record version {major_version}"
                    ));
                }
            };
            if window.contains(&event.usn) {
                events.push(event);
            }

            offset += record_length;
        }

        eyre::ensure!(
            events.iter().all(|event| event.usn < advanced),
            "USN record exceeds returned journal cursor"
        );
        Ok(Self {
            next_usn: advanced.min(window.end),
            events,
        })
    }
}
