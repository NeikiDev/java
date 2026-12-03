//! SHA-256 checks for downloaded files.
//!
//! Downloads whose version the extension pins are compared with a hash kept
//! in this repository before they are used. A file that differs from the one
//! the hash was taken from is deleted instead of being run.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use zed_extension_api as zed;

/// SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// SHA-256 of a directory tree, for downloads that Zed unpacks itself.
///
/// It is the hash of a `sha256sum` listing of every regular file, with paths
/// relative to `dir`, separated by `/` and sorted bytewise. Run inside `dir`,
/// this gives the same value:
///
/// ```sh
/// find . -type f | cut -c3- | LC_ALL=C sort |
///     while IFS= read -r f; do shasum -a 256 "$f"; done | shasum -a 256
/// ```
pub fn sha256_tree(dir: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    collect_files(dir, "", &mut files)?;
    files.sort();
    let mut listing = Sha256::new();
    for relative in files {
        let hash = sha256_file(&dir.join(&relative))?;
        listing.update(format!("{hash}  {relative}\n"));
    }
    Ok(hex::encode(listing.finalize()))
}

/// Relative paths of the regular files below `dir`. Symlinks are skipped, as
/// `find -type f` does.
fn collect_files(dir: &Path, prefix: &str, files: &mut Vec<String>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&entry.path(), &relative, files)?;
        } else if file_type.is_file() {
            files.push(relative);
        }
    }
    Ok(())
}

/// Check a downloaded file against its expected SHA-256.
pub fn verify_file(path: &Path, expected: &str, label: &str) -> zed::Result<()> {
    let actual = sha256_file(path).map_err(|err| format!("Failed to check {label}: {err}"))?;
    compare(&actual, expected, label)
}

/// Check an unpacked download against its expected [`sha256_tree`].
pub fn verify_tree(dir: &Path, expected: &str, label: &str) -> zed::Result<()> {
    let actual = sha256_tree(dir).map_err(|err| format!("Failed to check {label}: {err}"))?;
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

/// A temporary sibling of `path` to download into before it is checked.
/// Hidden names are skipped by the pruning helpers.
pub fn partial_download_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.download"))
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

    /// The expected value was computed with the shell command in the
    /// documentation of [`sha256_tree`].
    #[test]
    fn tree_hash_matches_the_documented_shell_command() {
        let dir = temp_dir("tree");
        fs::create_dir_all(dir.join("extension/lib")).unwrap();
        fs::write(dir.join("extension/lib/a.jar"), b"jar").unwrap();
        fs::write(dir.join("extension/package.json"), b"{}").unwrap();
        fs::write(dir.join("Z.xml"), b"<x/>").unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        assert_eq!(
            sha256_tree(&dir).unwrap(),
            "dfc541357a2cb7069c733dbcaf519625ebfc385c12c2a6201d9b569faca40140"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tree_hash_changes_with_content_and_names() {
        let dir = temp_dir("tree-change");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), b"1").unwrap();
        let original = sha256_tree(&dir).unwrap();

        fs::write(dir.join("a"), b"2").unwrap();
        let changed_content = sha256_tree(&dir).unwrap();
        assert_ne!(original, changed_content);

        fs::write(dir.join("a"), b"1").unwrap();
        fs::write(dir.join("b"), b"").unwrap();
        assert_ne!(original, sha256_tree(&dir).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_download_is_a_hidden_sibling() {
        assert_eq!(
            partial_download_path(Path::new("debugger/x.jar")),
            Path::new("debugger/.x.jar.download")
        );
    }

    #[test]
    fn sha256_hex_format() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }
}
