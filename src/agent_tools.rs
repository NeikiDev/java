//! The `intellij-tools` context server: the IntelliJ server's tools for
//! Zed's AI agent. It is `intellij-lsp-proxy` in its MCP mode (see
//! `crates/intellij-proxy/src/agent_tools.rs`), so no other program is
//! downloaded. The proxy is never downloaded for it either: Zed asks for the
//! command of every project, also those without the IntelliJ server, so it
//! uses the proxy the `intellij` language server already got.

use proxy_common::contract::{AGENT_TOOLS_ARG, ALL_AGENT_TOOLS_ARG};
use serde::Deserialize;
use zed_extension_api::{
    self as zed, ContextServerConfiguration, Project, serde_json::json,
    settings::ContextServerSettings,
};

use crate::{
    native_binary::NativeBinary,
    util::{get_curr_dir, path_to_string},
};

pub const CONTEXT_SERVER_ID: &str = "intellij-tools";

/// `context_servers.intellij-tools.settings`.
#[derive(Debug, Default, Deserialize, PartialEq)]
struct AgentToolsSettings {
    /// Offer only the tools that read (the default).
    read_only: Option<bool>,
    /// A locally built `intellij-lsp-proxy` to run instead of the downloaded
    /// one.
    lsp_proxy_path: Option<String>,
}

const NO_PROXY: &str = "The IntelliJ tools for the agent need the `intellij` language server: \
enable it (see the extension's README), open a Java file so it downloads its proxy, then restart \
Zed or turn the `intellij-tools` context server off and on in the agent settings.";

const INSTRUCTIONS: &str = "Gives Zed's AI agent the tools of JetBrains' IntelliJ language \
server (find symbols and usages, problems of a file, search, and with `\"read_only\": false` \
also rename, reformat and run configurations). The tools work in projects where the `intellij` \
language server runs. See \"IntelliJ tools for the AI agent\" in the extension's \
`docs/intellij.md`.";

/// The command Zed starts the context server with, in the project's folder.
pub fn command(project: &Project) -> zed::Result<zed::Command> {
    let settings = settings(project)?;
    let proxy = match &settings.lsp_proxy_path {
        Some(path) => path.clone(),
        None => NativeBinary::INTELLIJ_PROXY
            .installed_path()
            .map_err(|err| format!("{NO_PROXY} ({err})"))?,
    };
    let workdir = path_to_string(get_curr_dir()?)?;
    Ok(build_command(proxy, workdir, &settings))
}

/// What Zed shows when the user configures the context server.
pub fn configuration() -> ContextServerConfiguration {
    let schema = json!({
        "type": "object",
        "properties": {
            "read_only": {
                "type": "boolean",
                "default": true,
                "description": "Offer only the tools that read. false also offers tools that change files or run programs."
            },
            "lsp_proxy_path": {
                "type": "string",
                "description": "A locally built intellij-lsp-proxy to use instead of the downloaded one."
            }
        }
    });
    ContextServerConfiguration {
        installation_instructions: INSTRUCTIONS.to_string(),
        settings_schema: schema.to_string(),
        default_settings: json!({ "read_only": true }).to_string(),
    }
}

fn settings(project: &Project) -> zed::Result<AgentToolsSettings> {
    let settings = ContextServerSettings::for_project(CONTEXT_SERVER_ID, project)?;
    parse_settings(settings.settings)
}

fn parse_settings(settings: Option<zed::serde_json::Value>) -> zed::Result<AgentToolsSettings> {
    match settings {
        Some(value) if !value.is_null() => zed::serde_json::from_value(value).map_err(|err| {
            format!("Invalid settings of the `{CONTEXT_SERVER_ID}` context server: {err}")
        }),
        _ => Ok(AgentToolsSettings::default()),
    }
}

fn build_command(proxy: String, workdir: String, settings: &AgentToolsSettings) -> zed::Command {
    let mut args = vec![AGENT_TOOLS_ARG.to_string(), workdir];
    if settings.read_only == Some(false) {
        args.push(ALL_AGENT_TOOLS_ARG.to_string());
    }
    zed::Command {
        command: proxy,
        args,
        env: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_tools_are_the_default() {
        let command = build_command(
            "bin/intellij-lsp-proxy".into(),
            "/work/java".into(),
            &AgentToolsSettings::default(),
        );
        assert_eq!(command.command, "bin/intellij-lsp-proxy");
        assert_eq!(command.args, ["--agent-tools", "/work/java"]);
        assert!(command.env.is_empty());
    }

    #[test]
    fn all_tools_only_when_read_only_is_off() {
        let settings = parse_settings(Some(json!({ "read_only": false }))).unwrap();
        let command = build_command("proxy".into(), "/work/java".into(), &settings);
        assert_eq!(command.args, ["--agent-tools", "/work/java", "--all-tools"]);
        let settings = parse_settings(Some(json!({ "read_only": true }))).unwrap();
        let command = build_command("proxy".into(), "/work/java".into(), &settings);
        assert_eq!(command.args, ["--agent-tools", "/work/java"]);
    }

    #[test]
    fn settings_are_optional_and_checked() {
        assert_eq!(parse_settings(None), Ok(AgentToolsSettings::default()));
        assert_eq!(
            parse_settings(Some(zed::serde_json::Value::Null)),
            Ok(AgentToolsSettings::default())
        );
        assert_eq!(
            parse_settings(Some(
                json!({ "lsp_proxy_path": "/build/intellij-lsp-proxy" })
            ))
            .unwrap()
            .lsp_proxy_path
            .as_deref(),
            Some("/build/intellij-lsp-proxy")
        );
        assert!(parse_settings(Some(json!({ "read_only": "no" }))).is_err());
    }

    #[test]
    fn configuration_settings_are_valid_json() {
        let configuration = configuration();
        let schema: zed::serde_json::Value =
            zed::serde_json::from_str(&configuration.settings_schema).unwrap();
        assert_eq!(schema["properties"]["read_only"]["default"], true);
        let defaults: zed::serde_json::Value =
            zed::serde_json::from_str(&configuration.default_settings).unwrap();
        assert_eq!(defaults, json!({ "read_only": true }));
    }
}
