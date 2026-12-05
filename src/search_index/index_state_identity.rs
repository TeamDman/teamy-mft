use uuid::Uuid;

pub(super) const INDEX_STATE_MAGIC: &[u8; 8] = b"TMFTST8\0";
const STATE_KIND_OFFSET: usize = INDEX_STATE_MAGIC.len();
const GENERATION_OFFSET: usize = STATE_KIND_OFFSET + size_of::<u8>();
pub(super) const INDEX_STATE_IDENTITY_LEN: usize = GENERATION_OFFSET + size_of::<uuid::Bytes>();

/// The base generation to which an index's persisted state belongs.
///
/// This fixed prefix can be read without allocating the graph. It distinguishes
/// a base build from an overlay and prevents applying an overlay to a different build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexStateIdentity {
    /// A complete snapshot identified by its freshly generated build UUID.
    Base(Uuid),
    /// Changes that may only be applied to the base carrying this UUID.
    Overlay(Uuid),
}

impl IndexStateIdentity {
    /// Read only the fixed state prefix, without decoding file records.
    ///
    /// # Errors
    ///
    /// Returns an error for a truncated prefix, bad magic or unknown state kind.
    pub fn decode(bytes: &[u8]) -> eyre::Result<Self> {
        eyre::ensure!(
            bytes.len() >= INDEX_STATE_IDENTITY_LEN,
            "Truncated persisted index state identity"
        );
        eyre::ensure!(
            &bytes[..INDEX_STATE_MAGIC.len()] == INDEX_STATE_MAGIC,
            "Invalid persisted index state magic"
        );
        let generation = Uuid::from_slice(&bytes[GENERATION_OFFSET..INDEX_STATE_IDENTITY_LEN])?;
        match bytes[STATE_KIND_OFFSET] {
            0 => Ok(Self::Base(generation)),
            1 => Ok(Self::Overlay(generation)),
            kind => Err(eyre::eyre!("Unknown persisted index state kind {kind}")),
        }
    }
}
