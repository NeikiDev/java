//! JetBrains `intellij-server`: IntelliJ IDEA's Java engine exposed over LSP.
//!
//! The server is proprietary and requires an IntelliJ IDEA Ultimate or All
//! Products Pack subscription. It is downloaded directly from JetBrains; the
//! extension never redistributes it.
//!
//! Version discovery mirrors the official VS Code extension
//! (`JetBrains/intellij-server` on Open VSX), whose `server-bundle.json` pins
//! the server build it was released with. Archive names follow a fixed
//! per-platform pattern on `download.jetbrains.com`.
//!
//! JetBrains publishes the SHA-256 of every archive next to it
//! (`<archive>.sha256`). The archive is downloaded as one file, compared with
//! that hash, and only then unpacked ([`crate::archive`]); an archive that
//! does not match is deleted, and that version is not downloaded again for
//! an hour. The hash in `server-bundle.json` is not used: it belongs to the
//! macOS Apple Silicon archive only. The `.sha256` file comes from the same
//! host as the archive (which redirects to a CDN), so the check catches a
//! damaged or swapped download, not a compromised `download.jetbrains.com`.

use std::{
    fs::{self, File},
    io::Seek,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use sha2::{Digest, Sha256};
use zed_extension_api::{
    self as zed, Architecture, DownloadedFileType, LanguageServerId, Os, Worktree,
    current_platform, download_file,
    http_client::{HttpMethod, HttpRequest, fetch},
    make_file_executable,
    serde_json::{self, Value},
};

use crate::{
    archive::{ArchiveFormat, unpack},
    config::get_intellij_server_path,
    downloadable::Downloadable,
    integrity::{mismatch_message, parse_checksum_file, sha256_reader},
    util::{
        create_path_if_not_exists, is_valid_version, promote_staged, staging_path,
        with_download_status,
    },
};

const INSTALL_PATH: &str = "intellij";
/// Directory (inside a version directory) holding the unpacked server.
const SERVER_DIR: &str = "server";
const OPEN_VSX_EXTENSION: &str = "JetBrains/intellij-server";
const DOWNLOAD_BASE: &str = "https://download.jetbrains.com/language-server/intellij-server";
/// Number of hex characters of the EULA's SHA-256 the server expects in `--eula`.
const EULA_HASH_LEN: usize = 16;
/// How long a version is not downloaded again after its archive failed the
/// check against the same published hash.
const REJECTED_RETRY_SECONDS: u64 = 60 * 60;
/// How old a staging directory or archive file must be to count as left
/// behind by an install that was cut off, for example because Zed quit.
const STALE_STAGING_SECONDS: u64 = 24 * 60 * 60;

pub struct Intellij;

impl Downloadable for Intellij {
    const INSTALL_PATH: &'static str = INSTALL_PATH;

    fn find_local(&self) -> Option<PathBuf> {
        find_latest_installation(Path::new(INSTALL_PATH), current_platform().0)
    }

    fn fetch_latest_version(&self, _worktree: &Worktree) -> zed::Result<String> {
        let (target, ..) = platform_artifacts(current_platform())?;
        let metadata: Value = get_json(&format!(
            "https://open-vsx.org/api/{OPEN_VSX_EXTENSION}/{target}/latest"
        ))
        .map_err(|err| format!("Failed to query Open VSX for {OPEN_VSX_EXTENSION}: {err}"))?;
        let extension_version = metadata
            .get("version")
            .and_then(Value::as_str)
            .ok_or("Open VSX response did not contain an extension version")?;

        // `server-bundle.json` is the only place the server build is published.
        // The unpkg endpoint serves it without downloading the ~50 MB VSIX; it
        // ignores the target platform, but the server version is shared by all
        // platforms, so only `version` is read from it.
        let bundle: Value = get_json(&format!(
            "https://open-vsx.org/vscode/unpkg/{OPEN_VSX_EXTENSION}/{extension_version}/extension/server-bundle.json"
        ))
        .map_err(|err| format!("Failed to read IntelliJ server bundle metadata: {err}"))?;
        bundle
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "IntelliJ server bundle metadata did not contain a version".to_string())
    }

    fn download(
        &mut self,
        version: &str,
        language_server_id: &LanguageServerId,
        _worktree: &Worktree,
    ) -> zed::Result<PathBuf> {
        if !is_valid_version(version) {
            return Err(format!("Unexpected IntelliJ server version \"{version}\""));
        }
        let version_dir = PathBuf::from(INSTALL_PATH).join(version);
        let server_dir = version_dir.join(SERVER_DIR);
        let os = current_platform().0;

        if has_launcher(os)(&server_dir) {
            return Ok(server_dir);
        }

        remove_stale_staging(Path::new(INSTALL_PATH), unix_seconds());
        let archive = ServerArchive::new(version, current_platform())?;
        let staging = staging_path(Path::new(INSTALL_PATH), version)?;
        // A hidden sibling of the staging directory, so it never ends up in
        // the install and the pruning helpers leave it alone.
        let archive_file = staging.with_extension("archive");
        let installed = with_download_status(language_server_id, || {
            create_path_if_not_exists(&version_dir)
                .map_err(|err| format!("Failed to create IntelliJ server directory: {err}"))?;
            install(&archive, &archive_file, &staging, &server_dir, os)
        });
        let _ = fs::remove_file(&archive_file);
        let _ = fs::remove_dir_all(&staging);
        installed?;

        prune_old_versions(Path::new(INSTALL_PATH), version, os);
        Ok(server_dir)
    }

    fn user_configured_path(
        &self,
        configuration: &Option<Value>,
        worktree: &Worktree,
    ) -> Option<String> {
        get_intellij_server_path(configuration, worktree)
    }
}

/// Whether a server root holds the launcher, which marks a complete install.
fn has_launcher(os: Os) -> impl Fn(&Path) -> bool {
    move |root| launcher_path(root, os).is_file()
}

/// Path of the server launcher inside a server root.
pub fn launcher_path(server_root: &Path, os: Os) -> PathBuf {
    let launcher = match os {
        Os::Windows => "intellij-server.exe",
        _ => "intellij-server",
    };
    server_root.join("bin").join(launcher)
}

/// The `--eula` argument: the leading hex digits of the SHA-256 of the
/// server's bundled `EULA.txt`. Passing it records that the user accepted the
/// exact agreement text shipped with this server build.
pub fn eula_hash(server_root: &Path) -> zed::Result<String> {
    let eula_path = server_root.join("EULA.txt");
    let eula = fs::read(&eula_path)
        .map_err(|err| format!("Failed to read {}: {err}", eula_path.display()))?;
    Ok(hash_prefix(&eula))
}

fn hash_prefix(bytes: &[u8]) -> String {
    let digest = hex::encode(Sha256::digest(bytes));
    digest[..EULA_HASH_LEN].to_string()
}

/// The server archive of one version for one platform.
struct ServerArchive {
    version: String,
    name: String,
    format: ArchiveFormat,
}

impl ServerArchive {
    fn new(version: &str, platform: (Os, Architecture)) -> zed::Result<Self> {
        let (_, suffix, format) = platform_artifacts(platform)?;
        Ok(Self {
            version: version.to_string(),
            name: format!("intellij-server-{version}{suffix}"),
            format,
        })
    }

    fn url(&self) -> String {
        format!("{DOWNLOAD_BASE}/{}/{}", self.version, self.name)
    }

    fn checksum_url(&self) -> String {
        format!("{}.sha256", self.url())
    }

    fn label(&self) -> String {
        format!("IntelliJ server {}", self.version)
    }
}

/// Download `archive` to `archive_file`, check it against its published
/// SHA-256, unpack it into `staging` and move the server to `server_dir`.
fn install(
    archive: &ServerArchive,
    archive_file: &Path,
    staging: &Path,
    server_dir: &Path,
    os: Os,
) -> zed::Result<()> {
    let expected = expected_sha256(archive)?;
    let rejected = rejected_marker(&archive.version);
    if recently_rejected(&rejected, &expected, unix_seconds()) {
        return Err(format!(
            "The {} was not downloaded again: its last download did not match its expected \
             checksum less than an hour ago. If this keeps happening, please open an issue.",
            archive.label()
        ));
    }
    let url = archive.url();
    download_file(
        &url,
        &archive_file.to_string_lossy(),
        DownloadedFileType::Uncompressed,
    )
    .map_err(|err| format!("Failed to download IntelliJ server from {url}: {err}"))?;
    let Some((root, executables)) = unpack_verified(archive, archive_file, &expected, staging, os)?
    else {
        record_rejected(&rejected, &expected, unix_seconds());
        return Err(mismatch_message(&archive.label()));
    };
    // Fix permissions before the install becomes visible as `server/`,
    // so an interrupted pass is retried by the next download instead
    // of leaving a half-executable install that `find_local` accepts.
    if os != Os::Windows {
        make_executable(&executables)?;
        restore_executable_bits(&root)?;
    }
    promote_staged(&root, server_dir, has_launcher(os), "IntelliJ server")?;
    let _ = fs::remove_file(rejected);
    Ok(())
}

/// Check the downloaded `archive_file` against `expected`, unpack it into
/// `staging` and return the server root with the files to make executable,
/// or `None` when the archive does not match. The archive file is deleted
/// either way; nothing is unpacked from an archive that does not match.
fn unpack_verified(
    archive: &ServerArchive,
    archive_file: &Path,
    expected: &str,
    staging: &Path,
    os: Os,
) -> zed::Result<Option<(PathBuf, Vec<PathBuf>)>> {
    let unpacked = unpack_if_matching(archive, archive_file, expected, staging);
    let _ = fs::remove_file(archive_file);
    let Some(executables) = unpacked? else {
        return Ok(None);
    };

    // Archives wrap the server in a single top-level directory
    // (e.g. `intellij-server-2027.1/`); promote it to a stable name.
    let root = find_server_root(staging, os)
        .ok_or("Downloaded IntelliJ server archive did not contain bin/intellij-server")?;
    Ok(Some((root, executables)))
}

/// Unpack `archive_file` into `staging` when its SHA-256 is `expected`. The
/// file is opened once, so the bytes that are unpacked are the bytes that
/// were checked, whatever happens to the name in between.
fn unpack_if_matching(
    archive: &ServerArchive,
    archive_file: &Path,
    expected: &str,
    staging: &Path,
) -> zed::Result<Option<Vec<PathBuf>>> {
    let label = archive.label();
    let check_failed = |err: std::io::Error| format!("Failed to check {label}: {err}");
    let mut file = File::open(archive_file).map_err(check_failed)?;
    let actual = sha256_reader(&mut file).map_err(check_failed)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Ok(None);
    }
    file.rewind().map_err(check_failed)?;
    unpack(file, staging, archive.format)
        .map(Some)
        .map_err(|err| format!("Failed to unpack {label}: {err}"))
}

/// The SHA-256 JetBrains publishes for `archive`.
fn expected_sha256(archive: &ServerArchive) -> zed::Result<String> {
    let url = archive.checksum_url();
    let body = get(&url)
        .map_err(|err| format!("Failed to download the IntelliJ server checksum: {err}"))?;
    let text = String::from_utf8(body)
        .map_err(|_| format!("The IntelliJ server checksum at {url} is not text"))?;
    parse_checksum_file(&text, &archive.name)
        .map_err(|err| format!("Unexpected IntelliJ server checksum at {url}: {err}"))
}

/// Where a failed check of `version` is recorded. Hidden, so the pruning
/// helpers leave it alone.
fn rejected_marker(version: &str) -> PathBuf {
    let version_hash = proxy_common::contract::sha1_hex(version);
    Path::new(INSTALL_PATH).join(format!(".{version_hash}.rejected"))
}

/// Note that the archive published with the hash `expected` failed its check.
fn record_rejected(marker: &Path, expected: &str, now_seconds: u64) {
    if let Err(err) = fs::write(marker, format!("{expected} {now_seconds}")) {
        println!("Failed to record the failed IntelliJ server check: {err}");
    }
}

/// Whether the archive published with the hash `expected` failed its check
/// less than an hour ago. A new published hash is tried at once.
fn recently_rejected(marker: &Path, expected: &str, now_seconds: u64) -> bool {
    let Ok(record) = fs::read_to_string(marker) else {
        return false;
    };
    let mut fields = record.split_whitespace();
    let same_hash = fields.next() == Some(expected);
    let age = fields
        .next()
        .and_then(|recorded| recorded.parse::<u64>().ok())
        .and_then(|recorded| now_seconds.checked_sub(recorded));
    same_hash && age.is_some_and(|age| age < REJECTED_RETRY_SECONDS)
}

/// Delete staging directories and archive files that an interrupted install
/// left in `install_path`. Their names carry the time they were created
/// (see [`staging_path`]), so a running install of another window is left
/// alone.
fn remove_stale_staging(install_path: &Path, now_seconds: u64) {
    let Ok(entries) = fs::read_dir(install_path) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let stale = entry
            .file_name()
            .to_str()
            .is_some_and(|name| is_stale_staging(name, now_seconds));
        if !stale {
            continue;
        }
        let path = entry.path();
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(err) = removed {
            println!("Failed to remove {}: {err}", path.display());
        }
    }
}

/// Whether `name` is a staging name (`.<hash>.<nanoseconds>.<attempt>.tmp`
/// or the same with `.archive`) created more than a day ago.
fn is_stale_staging(name: &str, now_seconds: u64) -> bool {
    let fields: Vec<&str> = name.split('.').collect();
    let ["", _version_hash, created, _attempt, "tmp" | "archive"] = fields[..] else {
        return false;
    };
    created
        .parse::<u128>()
        .ok()
        .and_then(|nanoseconds| u64::try_from(nanoseconds / 1_000_000_000).ok())
        .and_then(|created| now_seconds.checked_sub(created))
        .is_some_and(|age| age >= STALE_STAGING_SECONDS)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A GET that does not follow redirects. The checksum must come from
/// `download.jetbrains.com` itself: if a redirect could send the request
/// elsewhere, whoever serves the archive could serve its hash too.
fn get(url: &str) -> zed::Result<Vec<u8>> {
    let response = fetch(
        &HttpRequest::builder()
            .method(HttpMethod::Get)
            .url(url)
            .build()?,
    )?;
    Ok(response.body)
}

fn get_json(url: &str) -> zed::Result<Value> {
    serde_json::from_slice(&get(url)?).map_err(|err| format!("Malformed JSON from {url}: {err}"))
}

/// Open VSX target, archive suffix and archive format published for each
/// platform. The macOS `.sit` archives are plain zip files.
fn platform_artifacts(
    platform: (Os, Architecture),
) -> zed::Result<(&'static str, &'static str, ArchiveFormat)> {
    use ArchiveFormat::{GzipTar, Zip};
    Ok(match platform {
        (Os::Mac, Architecture::Aarch64) => ("darwin-arm64", "-aarch64.sit", Zip),
        (Os::Mac, Architecture::X8664) => ("darwin-x64", ".sit", Zip),
        (Os::Linux, Architecture::Aarch64) => ("linux-arm64", "-aarch64.tar.gz", GzipTar),
        (Os::Linux, Architecture::X8664) => ("linux-x64", ".tar.gz", GzipTar),
        (Os::Windows, Architecture::Aarch64) => ("win32-arm64", "-aarch64.win.zip", Zip),
        (Os::Windows, Architecture::X8664) => ("win32-x64", ".win.zip", Zip),
        (os, arch) => {
            return Err(format!(
                "The IntelliJ language server is not available for {os:?} {arch:?}"
            ));
        }
    })
}

/// Locate the server root: the extraction directory itself, or its single
/// top-level child, whichever contains the launcher.
fn find_server_root(extract_dir: &Path, os: Os) -> Option<PathBuf> {
    if launcher_path(extract_dir, os).is_file() {
        return Some(extract_dir.to_path_buf());
    }
    fs::read_dir(extract_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.is_dir() && launcher_path(path, os).is_file())
}

/// Version directories under `install_path` (dot-files excluded), oldest
/// first, with whether each holds a complete install.
fn installed_versions(install_path: &Path, os: Os) -> Vec<(Vec<u64>, String, bool)> {
    let Ok(entries) = fs::read_dir(install_path) else {
        return Vec::new();
    };
    let mut versions: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .map(|name| {
            let complete = launcher_path(&install_path.join(&name).join(SERVER_DIR), os).is_file();
            (version_key(&name), name, complete)
        })
        .collect();
    versions.sort();
    versions
}

/// Newest complete installation under `install_path`, by version directory.
fn find_latest_installation(install_path: &Path, os: Os) -> Option<PathBuf> {
    installed_versions(install_path, os)
        .into_iter()
        .rfind(|(.., complete)| *complete)
        .map(|(_, name, _)| install_path.join(name).join(SERVER_DIR))
}

/// Delete installs other than the current and the previous one. The previous
/// version is kept because a server started from it in another window may
/// still be running and loading files from it (plugin jars, the JBR's
/// `jspawnhelper`); it is pruned once a newer version supersedes it. Only a
/// complete install counts as the previous version, so a directory left by a
/// failed download never takes its place. Dot-files (update-check markers)
/// are never touched.
fn prune_old_versions(install_path: &Path, current: &str, os: Os) {
    let mut versions = installed_versions(install_path, os);
    versions.retain(|(_, name, _)| name != current);
    if let Some(previous) = versions.iter().rposition(|(.., complete)| *complete) {
        versions.remove(previous);
    }
    for (_, name, _) in versions {
        if let Err(err) = fs::remove_dir_all(install_path.join(&name)) {
            println!("Failed to remove old IntelliJ server {name}: {err}");
        }
    }
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

/// Zip extraction does not reliably preserve Unix permissions, and the server
/// launches several native helpers (the launcher, the bundled JBR's `java`,
/// `jspawnhelper`, pty4j's spawn helper). Re-apply the executable bit to every
/// file in a `bin/` directory and to the known helpers.
fn restore_executable_bits(server_dir: &Path) -> zed::Result<()> {
    let mut pending = vec![server_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let in_bin = dir.file_name().is_some_and(|name| name == "bin");
        for entry in entries.filter_map(Result::ok) {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file() && (in_bin || is_native_helper(&path)) {
                set_executable(&path)?;
            }
        }
    }
    Ok(())
}

/// Apply the executable bits the archive records (for example the JBR's
/// `jexec` on Linux), which WASI cannot set while unpacking.
fn make_executable(paths: &[PathBuf]) -> zed::Result<()> {
    paths.iter().try_for_each(|path| set_executable(path))
}

fn set_executable(path: &Path) -> zed::Result<()> {
    make_file_executable(&path.to_string_lossy())
        .map_err(|err| format!("Failed to make {} executable: {err}", path.display()))
}

fn is_native_helper(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "jspawnhelper" || name.ends_with("spawn-helper"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        crate::util::test_util::unique_temp_dir(&format!("intellij-{label}"))
    }

    fn make_server(root: &Path) {
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(launcher_path(root, Os::Linux), b"").unwrap();
    }

    #[test]
    fn archive_suffixes_match_jetbrains_naming() {
        let cases = [
            ((Os::Mac, Architecture::Aarch64), "-aarch64.sit"),
            ((Os::Mac, Architecture::X8664), ".sit"),
            ((Os::Linux, Architecture::Aarch64), "-aarch64.tar.gz"),
            ((Os::Linux, Architecture::X8664), ".tar.gz"),
            ((Os::Windows, Architecture::Aarch64), "-aarch64.win.zip"),
            ((Os::Windows, Architecture::X8664), ".win.zip"),
        ];
        for (platform, suffix) in cases {
            let (_, actual, format) = platform_artifacts(platform).unwrap();
            assert_eq!(actual, suffix);
            let expected_format = if suffix.ends_with(".tar.gz") {
                ArchiveFormat::GzipTar
            } else {
                ArchiveFormat::Zip
            };
            assert_eq!(format, expected_format, "{suffix}");
        }
        assert!(platform_artifacts((Os::Linux, Architecture::X86)).is_err());
    }

    #[test]
    fn checksums_are_published_next_to_the_archive() {
        let archive = ServerArchive::new("271.3588.0", (Os::Linux, Architecture::Aarch64)).unwrap();
        assert_eq!(archive.name, "intellij-server-271.3588.0-aarch64.tar.gz");
        assert_eq!(
            archive.url(),
            "https://download.jetbrains.com/language-server/intellij-server/271.3588.0/\
             intellij-server-271.3588.0-aarch64.tar.gz"
        );
        assert_eq!(
            archive.checksum_url(),
            "https://download.jetbrains.com/language-server/intellij-server/271.3588.0/\
             intellij-server-271.3588.0-aarch64.tar.gz.sha256"
        );
        assert!(ServerArchive::new("271.1", (Os::Windows, Architecture::X86)).is_err());
    }

    fn write_server_zip(path: &Path) {
        use std::io::Write;
        use zip::{ZipWriter, write::SimpleFileOptions};

        let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
        let options = SimpleFileOptions::default().unix_permissions(0o755);
        zip.start_file("intellij-server-2027.1/bin/intellij-server", options)
            .unwrap();
        zip.write_all(b"launcher").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn matching_archive_is_unpacked_and_deleted() {
        let dir = temp_dir("verified");
        fs::create_dir_all(&dir).unwrap();
        let archive = ServerArchive::new("271.1", (Os::Mac, Architecture::Aarch64)).unwrap();
        let archive_file = dir.join("server.archive");
        write_server_zip(&archive_file);
        let expected = crate::integrity::sha256_file(&archive_file).unwrap();
        let staging = dir.join("staging");

        let (root, executables) =
            unpack_verified(&archive, &archive_file, &expected, &staging, Os::Mac)
                .unwrap()
                .unwrap();

        assert_eq!(root, staging.join("intellij-server-2027.1"));
        assert_eq!(executables, [launcher_path(&root, Os::Mac)]);
        assert!(!archive_file.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mismatching_archive_is_deleted_and_not_unpacked() {
        let dir = temp_dir("mismatch");
        fs::create_dir_all(&dir).unwrap();
        let archive = ServerArchive::new("271.1", (Os::Mac, Architecture::Aarch64)).unwrap();
        let archive_file = dir.join("server.archive");
        write_server_zip(&archive_file);
        let staging = dir.join("staging");

        let unpacked =
            unpack_verified(&archive, &archive_file, &"0".repeat(64), &staging, Os::Mac).unwrap();

        assert!(unpacked.is_none());
        assert!(!archive_file.exists());
        assert!(!staging.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_check_is_not_repeated_for_an_hour() {
        let dir = temp_dir("rejected");
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(".version.rejected");
        let expected = "a".repeat(64);
        assert!(!recently_rejected(&marker, &expected, 1_000));

        record_rejected(&marker, &expected, 1_000);

        assert!(recently_rejected(&marker, &expected, 1_000));
        assert!(recently_rejected(
            &marker,
            &expected,
            1_000 + REJECTED_RETRY_SECONDS - 1
        ));
        assert!(!recently_rejected(
            &marker,
            &expected,
            1_000 + REJECTED_RETRY_SECONDS
        ));
        // A new published hash, or a clock that went back, is tried at once.
        assert!(!recently_rejected(&marker, &"b".repeat(64), 1_000));
        assert!(!recently_rejected(&marker, &expected, 999));
        fs::write(&marker, "not a record").unwrap();
        assert!(!recently_rejected(&marker, &expected, 1_000));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_old_staging_leftovers_are_removed() {
        let install = temp_dir("stale");
        let day = STALE_STAGING_SECONDS;
        let now = 10 * day;
        let nanoseconds = |seconds: u64| u128::from(seconds) * 1_000_000_000;
        let old = nanoseconds(now - day);
        let fresh = nanoseconds(now - day + 1);
        fs::create_dir_all(install.join(format!(".abc.{old}.0.tmp/server"))).unwrap();
        fs::create_dir_all(install.join(format!(".abc.{fresh}.0.tmp"))).unwrap();
        fs::write(install.join(format!(".abc.{old}.0.archive")), "x").unwrap();
        fs::write(install.join(format!(".abc.{fresh}.1.archive")), "x").unwrap();
        fs::write(install.join(".update_checked"), "x").unwrap();
        fs::write(install.join(".abc.rejected"), "x").unwrap();
        make_server(&install.join("271.1.0").join(SERVER_DIR));

        remove_stale_staging(&install, now);

        let mut left: Vec<_> = fs::read_dir(&install)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                format!(".abc.{fresh}.0.tmp"),
                format!(".abc.{fresh}.1.archive"),
                ".abc.rejected".to_string(),
                ".update_checked".to_string(),
                "271.1.0".to_string(),
            ]
        );
        fs::remove_dir_all(install).unwrap();
    }

    #[test]
    fn versions_cannot_leave_the_install_directory() {
        assert!(is_valid_version("271.3588.0"));
        assert!(is_valid_version("272.1-EAP"));
        for version in [
            "",
            "..",
            "../271.1",
            "271/../..",
            "271..1",
            r"271\1",
            ".hidden",
        ] {
            assert!(!is_valid_version(version), "{version}");
        }
    }

    #[test]
    fn eula_hash_is_sha256_prefix() {
        // sha256("abc") = ba7816bf8f01cfea414140de5dae2223...
        assert_eq!(hash_prefix(b"abc"), "ba7816bf8f01cfea");
    }

    #[test]
    fn server_root_is_promoted_from_single_child() {
        let extract = temp_dir("root");
        let nested = extract.join("intellij-server-2027.1");
        make_server(&nested);
        assert_eq!(find_server_root(&extract, Os::Linux), Some(nested));
        fs::remove_dir_all(extract).unwrap();
    }

    #[test]
    fn server_root_accepts_flat_archive() {
        let extract = temp_dir("flat");
        make_server(&extract);
        assert_eq!(find_server_root(&extract, Os::Linux), Some(extract.clone()));
        fs::remove_dir_all(extract).unwrap();
    }

    #[test]
    fn pruning_keeps_current_and_previous_versions() {
        let install = temp_dir("prune");
        for version in ["271.1.0", "271.2.0", "271.10.0", "272.1.0"] {
            make_server(&install.join(version).join(SERVER_DIR));
        }
        // Left by a failed download: newer, but not a usable previous version.
        fs::create_dir_all(install.join("271.20.0")).unwrap();
        fs::write(install.join(".update_checked"), "x").unwrap();
        prune_old_versions(&install, "272.1.0", Os::Linux);
        let mut left: Vec<_> = fs::read_dir(&install)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".update_checked", "271.10.0", "272.1.0"]);
        fs::remove_dir_all(install).unwrap();
    }

    #[test]
    fn latest_installation_compares_numerically() {
        let install = temp_dir("install");
        make_server(&install.join("271.999.0").join(SERVER_DIR));
        make_server(&install.join("271.3588.0").join(SERVER_DIR));
        // Incomplete install (no launcher) is ignored.
        fs::create_dir_all(install.join("272.1.0").join(SERVER_DIR)).unwrap();
        assert_eq!(
            find_latest_installation(&install, Os::Linux),
            Some(install.join("271.3588.0").join(SERVER_DIR))
        );
        fs::remove_dir_all(install).unwrap();
    }
}
