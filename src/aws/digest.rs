use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use walkdir::WalkDir;

use crate::{CliError, IOError};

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

/// The files under `dir`, each with its path relative to `dir`, sorted by
/// path component (`api/` before `api-worker/`, which a string sort reverses).
pub(super) fn sorted_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, CliError> {
    let mut files = Vec::new();
    for entry in WalkDir::new(dir) {
        let entry = entry.map_err(|e| IOError::with_debug(&e))?;
        if entry.file_type().is_file() {
            let path = entry.into_path();
            let name = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            files.push((name, path));
        }
    }
    files.sort_by(|(_, a), (_, b)| a.cmp(b));
    Ok(files)
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_sorted_by_path_component() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["api-worker/a", "api/a", "b"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, name).unwrap();
        }
        let names: Vec<_> = sorted_files(dir.path())
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["api/a", "api-worker/a", "b"]);
    }
}
