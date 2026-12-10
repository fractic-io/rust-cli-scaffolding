use sha2::{Digest as _, Sha256};

// Public interface.
// ----------------------------------------------------------------------------

/// A short digest of a sequence of byte strings. Each part is hashed with its
/// length, so that moving bytes from one part to the next changes the digest.
pub(super) struct ContentDigest(Sha256);

impl ContentDigest {
    pub(super) fn new() -> Self {
        Self(Sha256::new())
    }

    pub(super) fn add(&mut self, part: &[u8]) {
        self.0.update((part.len() as u64).to_le_bytes());
        self.0.update(part);
    }

    /// The first 8 bytes of the hash, in hex.
    pub(super) fn finish(self) -> String {
        hex::encode(&self.0.finalize()[..8])
    }
}
