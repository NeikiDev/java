//! SHA-256 checks for downloaded files.
//!
//! The programs from this repository's releases are compared with a hash
//! kept in this repository before they are used. The IntelliJ server archive
//! is compared with the `.sha256` file JetBrains publishes next to it. A file
//! that differs from the one the hash was taken from is deleted instead of
//! being run.

use std::{
    fs,
    io::{self, BufReader, Read},
    path::Path,
};

use sha2::{Digest, Sha256};
use zed_extension_api as zed;

/// Large reads keep the number of WASI calls low for archives of 400 MB.
const READ_BUFFER_SIZE: usize = 1 << 20;

/// SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(fs::File::open(path)?)
}

/// SHA-256 of everything left in `reader`, as lowercase hex.
pub fn sha256_reader(reader: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, reader);
    io::copy(&mut reader, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// The hash in a checksum file in `sha256sum` format (`<hash> *<file name>`).
/// When the file names a file, it must be `file_name`.
pub fn parse_checksum_file(text: &str, file_name: &str) -> zed::Result<String> {
    let mut fields = text.split_whitespace();
    let hash = fields
        .next()
        .ok_or("The checksum file is empty")?
        .to_ascii_lowercase();
    if !is_sha256_hex(&hash) {
        return Err("The checksum file does not start with a SHA-256".to_string());
    }
    if let Some(name) = fields.next() {
        let name = name.strip_prefix('*').unwrap_or(name);
        if name != file_name {
            return Err(format!(
                "The checksum file is for {name}, not for {file_name}"
            ));
        }
    }
    if fields.next().is_some() {
        return Err("The checksum file has more than one entry".to_string());
    }
    Ok(hash)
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
    fn checksum_files_name_the_archive() {
        let hash = "4e6a20b92b6e0c79627fa1a9a1f8f3eed45a40c8abe3fe731240c05faf9dd4dd";
        let name = "intellij-server-271.3588.0-aarch64.sit";
        // As published by JetBrains: binary mode marker, no trailing newline.
        assert_eq!(
            parse_checksum_file(&format!("{hash} *{name}"), name).unwrap(),
            hash
        );
        assert_eq!(
            parse_checksum_file(&format!("{hash}  {name}\n"), name).unwrap(),
            hash
        );
        assert_eq!(
            parse_checksum_file(&hash.to_ascii_uppercase(), name).unwrap(),
            hash
        );

        let other = parse_checksum_file(&format!("{hash} *intellij-server.tar.gz"), name);
        assert!(other.unwrap_err().contains("not for"));
        for text in [
            "",
            "\n",
            "abc *intellij-server-271.3588.0-aarch64.sit",
            "<html>Not found</html>",
            &format!("{hash} *{name}\n{hash} *{name}"),
        ] {
            assert!(parse_checksum_file(text, name).is_err(), "{text}");
        }
    }

    #[test]
    fn sha256_hex_format() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }
}
