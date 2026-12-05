use crate::cli::RecoveryCommand;
use crate::machine::DriveArtifactInfo;
use crate::search_index::IndexStateIdentity;
use crate::search_index::SearchIndexHeader;
use crate::search_index::format::SEARCH_INDEX_HEADER_LEN;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::index_state_identity::INDEX_STATE_IDENTITY_LEN;
use crate::search_index::published_index_file_revision::PublishedIndexFileRevision;
use crate::windows_utils::storage::DriveLetterPattern;
use eyre::Context;
use std::fs::File;
use std::io::Read;
use uuid::Uuid;

/// A published base generation and the exact overlay file observed beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedIndexRevision {
    pub base_generation: Uuid,
    overlay: Option<PublishedIndexFileRevision>,
}

impl PublishedIndexRevision {
    /// Read publication identity without mapping or decoding the file identity graph.
    ///
    /// # Errors
    ///
    /// Returns an error for missing or invalid base state, unsupported index versions,
    /// an unexpected drive, or an overlay whose file identity cannot be inspected.
    pub fn load(paths: &DriveArtifactInfo) -> eyre::Result<Self> {
        let mut file = File::open(&paths.base_index_path).wrap_err_with(|| {
            format!(
                "Failed opening base index revision {}",
                paths.base_index_path.display()
            )
        })?;
        let mut header = [0_u8; SEARCH_INDEX_HEADER_LEN];
        file.read_exact(&mut header[..SearchIndexHeader::VERSION_PREFIX_LEN])?;
        let version =
            SearchIndexHeader::read_version(&header[..SearchIndexHeader::VERSION_PREFIX_LEN])?;
        if version != SEARCH_INDEX_VERSION {
            let recovery = RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(
                paths.drive_letter.to_string(),
            ))
            .render()?;
            eyre::bail!(
                "Unsupported search index version {version}; run `{recovery}` to rebuild it"
            );
        }
        file.read_exact(&mut header[SearchIndexHeader::VERSION_PREFIX_LEN..])?;
        let header = SearchIndexHeader::decode(&header)?;
        eyre::ensure!(
            header.drive_letter == paths.drive_letter,
            "Published base index belongs to another drive"
        );
        let state_len = header.state_len;
        let state_end = u64::try_from(SEARCH_INDEX_HEADER_LEN)?
            .checked_add(state_len)
            .ok_or_else(|| eyre::eyre!("Published index state length overflow"))?;
        eyre::ensure!(
            state_len >= u64::try_from(INDEX_STATE_IDENTITY_LEN)?
                && state_end <= file.metadata()?.len(),
            "Published base index is missing a complete persisted state prefix"
        );
        let mut identity = [0_u8; INDEX_STATE_IDENTITY_LEN];
        file.read_exact(&mut identity)?;
        let IndexStateIdentity::Base(base_generation) = IndexStateIdentity::decode(&identity)?
        else {
            eyre::bail!("Published base index contains overlay state");
        };
        let overlay = match File::open(&paths.overlay_index_path) {
            Ok(file) => Some(PublishedIndexFileRevision::from_file(&file)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!(
                        "Failed reading overlay revision {}",
                        paths.overlay_index_path.display()
                    )
                });
            }
        };
        Ok(Self {
            base_generation,
            overlay,
        })
    }
}

#[cfg(test)]
mod tests;
