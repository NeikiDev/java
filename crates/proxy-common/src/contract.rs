//! What the Zed extension (WASM) and `java-lsp-proxy` must agree on: how the
//! proxy is told which server it fronts, where its HTTP port is published
//! and how both sides prove who they are, and the navigation-cache folders. Both sides use these definitions, so a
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

/// Environment variable with the comment tags the IntelliJ proxy reports as
/// diagnostics (`lsp.intellij.settings.todo_tags`), separated by commas.
/// Unset means [`DEFAULT_TODO_TAGS`]; empty means none.
pub const TODO_TAGS_ENV: &str = "JAVA_LSP_PROXY_TODO_TAGS";

/// The comment tags reported when `todo_tags` is not set: the task tags
/// Eclipse and JDTLS use by default.
pub const DEFAULT_TODO_TAGS: &[&str] = &["TODO", "FIXME", "XXX"];

/// Whether `tag` can be passed in [`TODO_TAGS_ENV`]: not empty, at most 32
/// bytes, no whitespace and no comma.
pub fn is_valid_todo_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 32 && !tag.chars().any(|c| c.is_whitespace() || c == ',')
}

/// The [`TODO_TAGS_ENV`] value for `tags`, which must all be valid.
pub fn todo_tags_env_value(tags: &[String]) -> String {
    tags.join(",")
}

/// The tags a [`TODO_TAGS_ENV`] value names. Invalid entries are dropped.
pub fn todo_tags_from_env_value(value: Option<&str>) -> Vec<String> {
    match value {
        None => DEFAULT_TODO_TAGS
            .iter()
            .map(|tag| tag.to_string())
            .collect(),
        Some(value) => value
            .split(',')
            .map(str::trim)
            .filter(|tag| is_valid_todo_tag(tag))
            .map(str::to_string)
            .collect(),
    }
}

/// Environment variable with `lsp.intellij.settings.guess_method_arguments`:
/// what the IntelliJ proxy puts between the parentheses of a method chosen
/// from the completion list. Unset or unknown means the default,
/// [`MethodArguments::ParameterNames`].
pub const METHOD_ARGUMENTS_ENV: &str = "JAVA_LSP_PROXY_GUESS_METHOD_ARGUMENTS";

/// What goes between the parentheses of a completed method call. The names
/// are those of JDTLS's `java.completion.guessMethodArguments`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MethodArguments {
    /// Whatever the server inserts: empty parentheses.
    Off,
    /// The parameter names as snippet placeholders:
    /// `findByName(${1:firstName}, ${2:lastName})`.
    #[default]
    ParameterNames,
}

impl MethodArguments {
    /// Every mode, for messages that list the allowed setting values.
    pub const ALL: [Self; 2] = [Self::Off, Self::ParameterNames];

    /// The setting value naming this mode, also its [`METHOD_ARGUMENTS_ENV`]
    /// value.
    pub fn setting_value(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ParameterNames => "insertParameterNames",
        }
    }

    /// The mode a setting value names, `None` for an unknown value.
    pub fn from_setting_value(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.setting_value() == value)
    }

    /// The mode for a [`METHOD_ARGUMENTS_ENV`] value: the default when unset
    /// or unknown.
    pub fn from_env_value(value: Option<&str>) -> Self {
        value.and_then(Self::from_setting_value).unwrap_or_default()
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

/// Request header in which the extension repeats
/// [`SideChannelEndpoint::request_token`].
pub const REQUEST_TOKEN_HEADER: &str = "X-Java-Proxy-Token";
/// Response header in which the proxy repeats
/// [`SideChannelEndpoint::reply_token`].
pub const REPLY_TOKEN_HEADER: &str = "X-Java-Proxy-Reply";

/// Content of the port file (JSON): where the proxy's side channel listens,
/// and the two secrets that tie the extension and the proxy to each other.
/// Only who can read the file (the user running the editor) can use the
/// side channel or answer in the proxy's place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideChannelEndpoint {
    pub port: u16,
    /// Proves a request comes from the extension. Any other local program
    /// could otherwise make the server run commands.
    pub request_token: String,
    /// Proves a response comes from the proxy that wrote the file, not from
    /// a program that took the port over after the proxy was killed.
    pub reply_token: String,
}

impl SideChannelEndpoint {
    /// Whether `presented` is `expected`, compared without stopping at the
    /// first difference.
    pub fn same_token(expected: &str, presented: &str) -> bool {
        expected.len() == presented.len()
            && expected
                .bytes()
                .zip(presented.bytes())
                .fold(0, |difference, (a, b)| difference | (a ^ b))
                == 0
    }
}

/// Folder under the extension's work directory that holds the port files.
pub const PORT_FILE_DIR: &str = "proxy";

/// First argument of `intellij-lsp-proxy` when Zed starts it as the context
/// server for the AI agent: `--agent-tools <workdir> [--all-tools]`, in the
/// project as its current directory.
pub const AGENT_TOOLS_ARG: &str = "--agent-tools";
/// Argument after the work directory that also offers the tools that change
/// files or run programs. Without it only read-only tools are offered.
pub const ALL_AGENT_TOOLS_ARG: &str = "--all-tools";

/// `workspace/executeCommand` of the IntelliJ server that lists the tools it
/// offers to agents.
pub const LIST_AGENT_TOOLS_COMMAND: &str = "list-mcp-tools";
/// `workspace/executeCommand` of the IntelliJ server that runs one of those
/// tools: `arguments` is `[{ "tool": <name>, "arguments": <object> }]`.
pub const RUN_AGENT_TOOL_COMMAND: &str = "run-mcp-tool";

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

    #[test]
    fn method_arguments_round_trip_through_the_environment() {
        for mode in MethodArguments::ALL {
            assert_eq!(
                MethodArguments::from_env_value(Some(mode.setting_value())),
                mode
            );
        }
        assert_eq!(
            MethodArguments::from_env_value(None),
            MethodArguments::ParameterNames
        );
        assert_eq!(
            MethodArguments::from_env_value(Some("insertBestGuessedArguments")),
            MethodArguments::ParameterNames
        );
        assert_eq!(MethodArguments::from_setting_value("Off"), None);
    }

    #[test]
    fn todo_tags_round_trip_through_the_environment() {
        let tags = vec!["TODO".to_string(), "@todo".to_string(), "HACK".to_string()];
        let value = todo_tags_env_value(&tags);
        assert_eq!(todo_tags_from_env_value(Some(&value)), tags);
    }

    #[test]
    fn unset_todo_tags_mean_the_defaults_and_empty_means_none() {
        assert_eq!(todo_tags_from_env_value(None), ["TODO", "FIXME", "XXX"]);
        assert!(todo_tags_from_env_value(Some("")).is_empty());
        assert_eq!(
            todo_tags_from_env_value(Some("TODO,, ,FIXME")),
            ["TODO", "FIXME"]
        );
    }

    #[test]
    fn validates_todo_tags() {
        assert!(is_valid_todo_tag("TODO"));
        assert!(is_valid_todo_tag("@todo"));
        assert!(!is_valid_todo_tag(""));
        assert!(!is_valid_todo_tag("TO DO"));
        assert!(!is_valid_todo_tag("A,B"));
        assert!(!is_valid_todo_tag(&"X".repeat(33)));
    }
}
