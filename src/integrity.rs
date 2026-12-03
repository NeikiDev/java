//! SHA-256 checks for downloaded files.
//!
//! The programs from this repository's releases are compared with a hash
//! kept in this repository before they are used. A file that differs from
//! the one the hash was taken from is deleted instead of being run.

use std::{fs, io, path::Path};

use sha2::{Digest, Sha256};
use zed_extension_api as zed;

/// SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Check a downloaded file against its expected SHA-256.
pub fn verify_file(path: &Path, expected: &str, label: &str) -> zed::Result<()> {
    let actual = sha256_file(path).map_err(|err| format!("Failed to check {label}: {err}"))?;
    compare(&actual, expected, label)
}

fn compare(actual: &str, expected: &str, label: &str) -> zed::Result<()> {
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(mismatch_message(label))
    }
}

/// The error shown when a download does not match its hash.
pub fn mismatch_message(label: &str) -> String {
    format!(
        "The downloaded {label} did not match its expected checksum, so it was deleted and not \
         used. Restart the language server to download it again. If this keeps happening, \
         please open an issue."
    )
}

/// Whether `value` looks like a SHA-256 in lowercase hex.
#[cfg(test)]
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        crate::util::test_util::unique_temp_dir(&format!("integrity-{label}"))
    }

    #[test]
    fn file_hash_is_plain_sha256() {
        let dir = temp_dir("file");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("abc");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify_file(&path, &sha256_file(&path).unwrap(), "test file").is_ok());
        assert!(verify_file(&path, &"0".repeat(64), "test file").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sha256_hex_format() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }
}
