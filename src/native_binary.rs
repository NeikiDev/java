use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use zed_extension_api::{
    self as zed, DownloadedFileType, LanguageServerId, Worktree,
    serde_json::{self, Value},
};

use crate::{
    config::{get_gradle_bridge_path, get_lsp_proxy_path},
    integrity::verify_file,
    util::{
        NATIVE_BIN_DIR, extension_release_version, native_binary_override, platform_asset_name,
        platform_exec_name, remove_all_directories_except, with_download_status,
    },
};

const GITHUB_REPO: &str = "NeikiDev/java";

/// SHA-256 of the program inside each release asset, written by the release
/// workflow (see `docs/releasing.md`).
const RELEASE_CHECKSUMS: &str = include_str!("../release-checksums.json");

/// A native helper binary published with each extension release
/// (`java-lsp-proxy`, `intellij-lsp-proxy`, `gradle-lsp-bridge`): an explicit
/// setting wins, then a
/// locally built copy, else the release asset, checked against
/// [`RELEASE_CHECKSUMS`].
pub struct NativeBinary {
    name: &'static str,
    configured_path: fn(&Option<Value>, &Worktree) -> Option<String>,
}

impl NativeBinary {
    /// The proxy JDTLS is launched through.
    pub const PROXY: Self = Self {
        name: "java-lsp-proxy",
        configured_path: get_lsp_proxy_path,
    };

    /// The proxy the IntelliJ server is launched through. Its path setting
    /// has the same name as the JDTLS proxy's (`lsp_proxy_path`), in the
    /// IntelliJ server's settings.
    pub const INTELLIJ_PROXY: Self = Self {
        name: "intellij-lsp-proxy",
        configured_path: get_lsp_proxy_path,
    };

    /// The bridge between Zed and the Gradle Language Server, which drives
    /// the real `gradle-server.jar` over JSON-RPC.
    pub const GRADLE_BRIDGE: Self = Self {
        name: "gradle-lsp-bridge",
        configured_path: get_gradle_bridge_path,
    };

    pub fn binary_path(
        &self,
        configuration: &Option<Value>,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<String> {
        if let Some(path) = (self.configured_path)(configuration, worktree) {
            return Ok(path);
        }
        let exec = platform_exec_name(self.name);
        let path = match native_binary_override(&exec) {
            Some(path) => path,
            None => self.install(&extension_release_version(), &exec, language_server_id)?,
        };
        Ok(path.to_string_lossy().to_string())
    }

    /// The program the language server already got, without downloading
    /// it: a locally built copy, else the release binary if it is present
    /// and matches its checksum.
    pub fn installed_path(&self) -> zed::Result<String> {
        let exec = platform_exec_name(self.name);
        if let Some(path) = native_binary_override(&exec) {
            return Ok(path.to_string_lossy().to_string());
        }
        let release = self.release_file(&extension_release_version(), &exec)?;
        if !release.path.is_file() {
            return Err(format!("{} is not downloaded yet", release.label));
        }
        verify_file(&release.path, &release.expected, &release.label)?;
        Ok(release.path.to_string_lossy().to_string())
    }

    /// Where the program of release `version` goes, and its checksum.
    fn release_file(&self, version: &str, exec: &str) -> zed::Result<ReleaseFile> {
        let (asset, file_type) = platform_asset_name(self.name)?;
        let dir = Path::new(NATIVE_BIN_DIR).join(version);
        Ok(ReleaseFile {
            file_type,
            expected: release_checksum(RELEASE_CHECKSUMS, version, &asset)?,
            label: format!("{} {version}", self.name),
            path: dir.join(exec),
            dir,
            asset,
        })
    }

    /// Return the verified release binary, downloading it when it is missing
    /// or does not match its checksum.
    fn install(
        &self,
        version: &str,
        exec: &str,
        language_server_id: &LanguageServerId,
    ) -> zed::Result<PathBuf> {
        let name = self.name;
        let ReleaseFile {
            asset,
            file_type,
            expected,
            label,
            dir: version_dir,
            path: bin_path,
        } = self.release_file(version, exec)?;

        if bin_path.is_file() {
            if verify_file(&bin_path, &expected, &label).is_ok() {
                return Ok(bin_path);
            }
            // Damaged or not the published file: replace it. Only this
            // program's file: the other programs of the release share the
            // folder and may be running (on Windows they cannot be deleted
            // then, which would block this install too).
            fs::remove_file(&bin_path).map_err(|err| format!("Failed to remove {label}: {err}"))?;
        } else if bin_path.is_dir() {
            fs::remove_dir_all(&bin_path)
                .map_err(|err| format!("Failed to remove invalid {name} path: {err}"))?;
        }

        let download_url =
            format!("https://github.com/{GITHUB_REPO}/releases/download/{version}/{asset}");
        let bin_path_str = bin_path.to_string_lossy().to_string();
        let installed = with_download_status(language_server_id, || {
            zed::download_file(&download_url, &version_dir.to_string_lossy(), file_type)
                .map_err(|err| format!("Failed to download {name}: {err}"))?;
            if !bin_path.is_file() {
                return Err(format!(
                    "Downloaded {name} archive did not contain {bin_path_str}"
                ));
            }
            verify_file(&bin_path, &expected, &label)?;
            zed::make_file_executable(&bin_path_str)
                .map_err(|err| format!("Failed to make {name} executable at {bin_path_str}: {err}"))
        });
        if let Err(err) = installed {
            // Again only this program's file, not its siblings in the folder.
            let _ = fs::remove_file(&bin_path);
            return Err(err);
        }
        let _ = remove_all_directories_except(NATIVE_BIN_DIR, version);

        Ok(bin_path)
    }
}

/// The program of one release in the extension's folder.
struct ReleaseFile {
    asset: String,
    file_type: DownloadedFileType,
    expected: String,
    label: String,
    dir: PathBuf,
    path: PathBuf,
}

#[derive(Deserialize)]
struct ReleaseChecksums {
    version: String,
    sha256: BTreeMap<String, String>,
}

/// The expected SHA-256 of the program in `asset` of release `version`.
fn release_checksum(checksums: &str, version: &str, asset: &str) -> zed::Result<String> {
    let checksums: ReleaseChecksums = serde_json::from_str(checksums)
        .map_err(|err| format!("release-checksums.json is malformed: {err}"))?;
    if checksums.version != version {
        return Err(format!(
            "This copy of the extension has no checksums for release {version} yet, so it \
             cannot check {asset}. Update it (`git pull`) and reinstall the dev extension. \
             To use a program you built yourself, set its path in the settings."
        ));
    }
    checksums.sha256.get(asset).cloned().ok_or_else(|| {
        format!(
            "No checksum for {asset} in release {version}, so it cannot be downloaded. \
                 To use a program you built yourself, set its path in the settings."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity::is_sha256_hex;

    #[test]
    fn bundled_checksums_are_well_formed() {
        let checksums: ReleaseChecksums = serde_json::from_str(RELEASE_CHECKSUMS).unwrap();
        assert!(checksums.version.starts_with('v'));
        assert!(!checksums.sha256.is_empty());
        for (asset, hash) in &checksums.sha256 {
            assert!(
                [
                    "java-lsp-proxy-",
                    "intellij-lsp-proxy-",
                    "gradle-lsp-bridge-"
                ]
                .iter()
                .any(|program| asset.starts_with(program)),
                "{asset}"
            );
            assert!(is_sha256_hex(hash), "{asset}: {hash}");
        }
    }

    #[test]
    fn checksum_lookup_requires_the_matching_release() {
        let checksums = format!(
            r#"{{"version": "v1.0.0", "sha256": {{"java-lsp-proxy-linux-x86_64.tar.gz": "{}"}}}}"#,
            "a".repeat(64)
        );
        assert_eq!(
            release_checksum(&checksums, "v1.0.0", "java-lsp-proxy-linux-x86_64.tar.gz").unwrap(),
            "a".repeat(64)
        );
        assert!(
            release_checksum(&checksums, "v1.0.1", "java-lsp-proxy-linux-x86_64.tar.gz").is_err()
        );
        assert!(
            release_checksum(&checksums, "v1.0.0", "java-lsp-proxy-darwin-aarch64.tar.gz").is_err()
        );
        assert!(release_checksum("{", "v1.0.0", "x").is_err());
    }
}
