use crate::domain::DriveLetter;
use crate::search_index::SearchIndexFlags;
use eyre::Context;
use std::io::Write;
use std::ops::Range;
use uom::si::information::byte;
use uom::si::usize::Information;

/// Fixed on-disk header describing one drive and the lengths of its query and replay sections.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct SearchIndexHeader {
    /// Format version; decoding accepts only the current full-cutover representation.
    pub version: u16,
    /// Reserved format flags, currently required to be empty.
    pub flags: SearchIndexFlags,
    /// Drive whose paths and file identities this index describes.
    pub drive_letter: DriveLetter,
    /// Length of the raw snapshot used to build the base index.
    pub source_mft_len: Information,
    /// Number of terminal path rows in the query tables.
    pub node_count: u64,
    /// Encoded replay metadata bytes immediately following the fixed header.
    pub state_len: u64,
}

impl SearchIndexHeader {
    pub const MAGIC: &'static [u8; 8] = b"TMFTIDX\0";
    pub const CURRENT_VERSION: u16 = 10;
    const VERSION_BYTES: Range<usize> = Self::MAGIC.len()..Self::MAGIC.len() + size_of::<u16>();
    const FLAGS_BYTES: Range<usize> =
        Self::VERSION_BYTES.end..Self::VERSION_BYTES.end + size_of::<u16>();
    const DRIVE_LETTER_OFFSET: usize = Self::FLAGS_BYTES.end;
    const SOURCE_LENGTH_BYTES: Range<usize> = Self::DRIVE_LETTER_OFFSET + size_of::<u8>()
        ..Self::DRIVE_LETTER_OFFSET + size_of::<u8>() + size_of::<u64>();
    const NODE_COUNT_BYTES: Range<usize> =
        Self::SOURCE_LENGTH_BYTES.end..Self::SOURCE_LENGTH_BYTES.end + size_of::<u64>();
    const STATE_LENGTH_BYTES: Range<usize> =
        Self::NODE_COUNT_BYTES.end..Self::NODE_COUNT_BYTES.end + size_of::<u64>();
    pub const VERSION_PREFIX_LEN: usize = Self::VERSION_BYTES.end;
    pub const ENCODED_LEN: usize = Self::STATE_LENGTH_BYTES.end;

    /// Read the format version without assuming the rest of this version's layout.
    ///
    /// # Errors
    ///
    /// Returns an error for an incomplete prefix or invalid magic.
    pub fn read_version(bytes: &[u8]) -> eyre::Result<u16> {
        eyre::ensure!(
            bytes.len() >= Self::VERSION_PREFIX_LEN,
            "Truncated search index version prefix"
        );
        eyre::ensure!(
            &bytes[..Self::MAGIC.len()] == Self::MAGIC,
            "Invalid search index header magic"
        );
        Ok(u16::from_le_bytes(bytes[Self::VERSION_BYTES].try_into()?))
    }

    /// Recover a drive hint from the stable header prefix for version-error diagnostics.
    #[must_use]
    pub fn drive_letter_hint(bytes: &[u8]) -> Option<DriveLetter> {
        bytes
            .get(Self::DRIVE_LETTER_OFFSET)
            .copied()
            .and_then(|drive| DriveLetter::try_from(drive).ok())
    }

    /// Decode the current fixed header without reading its variable-length state or query body.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsupported version, truncated header, invalid flags/drive,
    /// or a source length that exceeds this process's addressable size.
    pub fn decode(bytes: &[u8]) -> eyre::Result<Self> {
        let version = Self::read_version(bytes)?;
        eyre::ensure!(
            version == Self::CURRENT_VERSION,
            "Unsupported search index version {version} (expected {})",
            Self::CURRENT_VERSION
        );
        eyre::ensure!(
            bytes.len() >= Self::ENCODED_LEN,
            "Invalid search index header: expected at least {} bytes, got {}",
            Self::ENCODED_LEN,
            bytes.len()
        );
        let flags =
            SearchIndexFlags::try_from(u16::from_le_bytes(bytes[Self::FLAGS_BYTES].try_into()?))
                .wrap_err("Invalid search index header flags")?;
        let drive_letter = DriveLetter::try_from(bytes[Self::DRIVE_LETTER_OFFSET])
            .wrap_err("Invalid search index header drive letter")?;
        let source_mft_len = Information::new::<byte>(
            usize::try_from(u64::from_le_bytes(
                bytes[Self::SOURCE_LENGTH_BYTES].try_into()?,
            ))
            .wrap_err("Search index source MFT length exceeds addressable size")?,
        );
        Ok(Self {
            version,
            flags,
            drive_letter,
            source_mft_len,
            node_count: u64::from_le_bytes(bytes[Self::NODE_COUNT_BYTES].try_into()?),
            state_len: u64::from_le_bytes(bytes[Self::STATE_LENGTH_BYTES].try_into()?),
        })
    }

    #[must_use]
    pub fn new(drive_letter: DriveLetter, source_mft_len: Information, node_count: u64) -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            flags: SearchIndexFlags::Reserved,
            drive_letter,
            source_mft_len,
            node_count,
            state_len: 0,
        }
    }

    /// Write the serialized search index header bytes to a writer.
    ///
    /// # Errors
    ///
    /// Returns an error if the source length cannot fit the on-disk `u64`
    /// or the writer cannot accept the complete header.
    pub fn write_to(&self, writer: &mut impl Write) -> std::io::Result<()> {
        let source_mft_len_bytes =
            u64::try_from(self.source_mft_len.get::<byte>()).map_err(std::io::Error::other)?;
        writer.write_all(Self::MAGIC)?;
        writer.write_all(&self.version.to_le_bytes())?;
        writer.write_all(&u16::from(self.flags).to_le_bytes())?;
        writer.write_all(&[u8::from(self.drive_letter)])?;
        writer.write_all(&source_mft_len_bytes.to_le_bytes())?;
        writer.write_all(&self.node_count.to_le_bytes())?;
        writer.write_all(&self.state_len.to_le_bytes())?;
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if the source length cannot fit the on-disk `u64`.
    pub fn extend_vec(&self, bytes: &mut Vec<u8>) -> std::io::Result<()> {
        let source_mft_len_bytes =
            u64::try_from(self.source_mft_len.get::<byte>()).map_err(std::io::Error::other)?;
        bytes.extend_from_slice(Self::MAGIC);
        bytes.extend_from_slice(&self.version.to_le_bytes());
        bytes.extend_from_slice(&u16::from(self.flags).to_le_bytes());
        bytes.push(u8::from(self.drive_letter));
        bytes.extend_from_slice(&source_mft_len_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.node_count.to_le_bytes());
        bytes.extend_from_slice(&self.state_len.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
