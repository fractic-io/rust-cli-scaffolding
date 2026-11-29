use std::{fs::File, io::Read as _, path::Path};

use sha2::{Digest as _, Sha256};
use tempfile::tempdir;
use walkdir::WalkDir;
use zip::ZipArchive;

use super::lambda_build::{lambda_build_env, LAMBDA_AARCH64_TARGET};
use crate::{
    define_cli_error, s3_upload_dir, CliError, CriticalError, ExecuteOptions, Executor, IOError,
    IOMode, Printer,
};

define_cli_error!(
    LambdaZipUnreadable,
    "Failed to read the built lambda zip '{path}'.",
    { path: &str }
);

// Public interface.
// ----------------------------------------------------------------------------

/// Builds every binary of the crate at `crate_dir` for Lambda and uploads
/// each as `s3://<bucket>/<key_prefix>/<digest>/<binary>/bootstrap.zip`.
/// Returns `<key_prefix>/<digest>`.
///
/// `<digest>` is taken from the binaries, so it changes when one of them
/// changes and only then. CloudFormation updates a function's code only when
/// its `S3Key` changes, so a template that builds the key from the returned
/// prefix deploys every new build, and leaves the functions alone when no
/// binary changed. One digest covers all the binaries: a change to one gives
/// every function a new key.
pub async fn cargo_lambda_build_to_s3(
    pr: &Printer,
    ex: &Executor,
    crate_dir: &Path,
    profile: &str,
    region: &str,
    bucket: &str,
    key_prefix: &str,
) -> Result<String, CliError> {
    pr.info("Building binaries...");
    let target_dir =
        tempdir().map_err(|e| CriticalError::with_debug("failed to get temp dir", &e))?;
    // Pin AL2023 glibc explicitly (do not use --arm64 alone): on Linux hosts that
    // share the aarch64 triple, bare --arm64 can native-link against host glibc.
    ex.execute_with_options(
        "cargo",
        &[
            "lambda",
            "build",
            "--output-format",
            "zip",
            "--lambda-dir",
            target_dir.path().to_str().ok_or_else(|| {
                CriticalError::new("failed to convert path from tempdir() to string")
            })?,
            "--release",
            "--target",
            LAMBDA_AARCH64_TARGET,
        ],
        IOMode::Attach,
        ExecuteOptions {
            dir: Some(crate_dir),
            env: Some(lambda_build_env()),
        },
    )
    .await?;
    let prefix = format!("{key_prefix}/{}", zipped_files_digest(target_dir.path())?);
    pr.info("Uploading zip files to S3...");
    s3_upload_dir(pr, profile, region, bucket, &prefix, target_dir.path()).await?;
    Ok(prefix)
}

// Helpers.
// ----------------------------------------------------------------------------

/// A short digest of the files inside the zips under `dir`, with their paths.
/// The zips themselves would not do: cargo-lambda stamps each entry with the
/// binary's modification time, so every rebuild of unchanged code gives a
/// different zip.
fn zipped_files_digest(dir: &Path) -> Result<String, CliError> {
    let mut zips = Vec::new();
    for entry in WalkDir::new(dir) {
        let entry = entry.map_err(|e| IOError::with_debug(&e))?;
        if entry.file_type().is_file() {
            zips.push(entry.into_path());
        }
    }
    zips.sort();
    let mut hasher = Sha256::new();
    for zip in zips {
        let name = zip.strip_prefix(dir).unwrap_or(&zip).to_string_lossy();
        let mut archive = File::open(&zip)
            .map_err(|e| LambdaZipUnreadable::with_debug(&name, &e))
            .and_then(|file| {
                ZipArchive::new(file).map_err(|e| LambdaZipUnreadable::with_debug(&name, &e))
            })?;
        for index in 0..archive.len() {
            let mut file = archive
                .by_index(index)
                .map_err(|e| LambdaZipUnreadable::with_debug(&name, &e))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| LambdaZipUnreadable::with_debug(&name, &e))?;
            for part in [name.as_bytes(), file.name_raw(), &bytes] {
                hasher.update((part.len() as u64).to_le_bytes());
                hasher.update(part);
            }
        }
    }
    Ok(hex::encode(&hasher.finalize()[..8]))
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{fs, io::Write as _};

    use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, ZipWriter};

    use super::*;

    /// Writes `<dir>/<binary>/bootstrap.zip` holding `bootstrap` with
    /// `content`, stamped with `hour`.
    fn write_zip(dir: &Path, binary: &str, content: &[u8], hour: u8) {
        fs::create_dir_all(dir.join(binary)).unwrap();
        let mut zip = ZipWriter::new(File::create(dir.join(binary).join("bootstrap.zip")).unwrap());
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(DateTime::from_date_and_time(2026, 1, 1, hour, 0, 0).unwrap());
        zip.start_file("bootstrap", options).unwrap();
        zip.write_all(content).unwrap();
        zip.finish().unwrap();
    }

    fn digest(zips: &[(&str, &[u8], u8)]) -> String {
        let dir = tempdir().unwrap();
        for (binary, content, hour) in zips {
            write_zip(dir.path(), binary, content, *hour);
        }
        zipped_files_digest(dir.path()).unwrap()
    }

    #[test]
    fn a_rebuild_of_the_same_binaries_keeps_the_digest() {
        assert_eq!(
            digest(&[("a", b"one", 1), ("b", b"two", 1)]),
            digest(&[("a", b"one", 2), ("b", b"two", 3)])
        );
    }

    #[test]
    fn a_changed_or_renamed_binary_changes_the_digest() {
        let before = digest(&[("a", b"one", 1), ("b", b"two", 1)]);
        assert_ne!(before, digest(&[("a", b"one", 1), ("b", b"twO", 1)]));
        assert_ne!(before, digest(&[("a", b"one", 1), ("c", b"two", 1)]));
        assert_ne!(before, digest(&[("a", b"one", 1)]));
    }
}
