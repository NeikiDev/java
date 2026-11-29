//! What the Zed extension (WASM) and `java-lsp-proxy` must agree on: how the
//! proxy is told which server it fronts, where its HTTP port is published,
//! and the navigation-cache folders. Both sides use these definitions, so a
//! change cannot leave one side behind.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};

/// Lowercase hex SHA-1 of `input`: names files and folders keyed by paths
/// or URIs without length or character limits.
pub fn sha1_hex(input: &str) -> String {
    hex::encode(Sha1::digest(input.as_bytes()))
}

/// Environment variable telling the proxy which server it fronts.
pub const SERVER_MODE_ENV: &str = "JAVA_LSP_PROXY_MODE";

/// The language server a proxy fronts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerMode {
    /// JDTLS (the default): `jdt://` decompilation, completion re-ranking.
    Jdtls,
    /// The IntelliJ server: `jar:` library sources, debug relay.
    Intellij,
}

impl ServerMode {
    /// The [`SERVER_MODE_ENV`] value selecting this mode.
    pub fn env_value(self) -> &'static str {
        match self {
            Self::Jdtls => "jdtls",
            Self::Intellij => "intellij",
        }
    }

    /// The mode for a [`SERVER_MODE_ENV`] value; JDTLS when unset.
    pub fn from_env_value(value: Option<&str>) -> Self {
        match value {
            Some("intellij") => Self::Intellij,
            _ => Self::Jdtls,
        }
    }

    /// File under `<workdir>/proxy/` holding the HTTP port of this mode's
    /// proxy for `workspace`. Per mode, so a JDTLS and an IntelliJ proxy on
    /// the same worktree do not collide.
    pub fn port_file_name(self, workspace: &str) -> String {
        let id = sha1_hex(workspace.trim_end_matches('/'));
        match self {
            Self::Jdtls => id,
            Self::Intellij => format!("{id}-intellij"),
        }
    }
}

/// Body of an HTTP POST to the proxy's side channel: an LSP request the proxy
/// forwards to its server (or handles itself), answered with the server's
/// JSON-RPC response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ProxyRequest {
    pub method: String,
    pub params: Value,
}

/// Folder the IntelliJ proxy extracts library sources into.
pub const LIBRARY_SOURCES_DIR: &str = "intellij_library_sources";
/// Folder the JDTLS proxy writes decompiled classes into.
pub const DECOMPILED_DIR: &str = "jdtls_decompiled";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_files_are_per_mode_and_fixed_length() {
        let workspace = format!("/Users/test/{}", "a".repeat(200));
        let jdtls = ServerMode::Jdtls.port_file_name(&workspace);
        assert_eq!(jdtls.len(), 40);
        assert_eq!(
            jdtls,
            ServerMode::Jdtls.port_file_name(&format!("{workspace}/"))
        );
        assert_eq!(
            ServerMode::Intellij.port_file_name(&workspace),
            format!("{jdtls}-intellij")
        );
    }

    #[test]
    fn modes_round_trip_through_the_environment() {
        for mode in [ServerMode::Jdtls, ServerMode::Intellij] {
            assert_eq!(ServerMode::from_env_value(Some(mode.env_value())), mode);
        }
        assert_eq!(ServerMode::from_env_value(None), ServerMode::Jdtls);
    }
}
