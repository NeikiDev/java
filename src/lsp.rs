use std::{fs, path::Path};

use proxy_common::contract::{
    PORT_FILE_DIR, ProxyRequest, REPLY_TOKEN_HEADER, REQUEST_TOKEN_HEADER, ServerMode,
    SideChannelEndpoint,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use zed_extension_api::{
    self as zed,
    http_client::{HttpMethod, HttpRequest, HttpResponse, fetch},
    serde_json::{self, Value},
};

/*
`java-lsp-proxy` and `intellij-lsp-proxy` start an HTTP server and write its
port, with two secrets, to `${workdir}/proxy/${hex(project_root)}` (with
`-intellij` appended for the IntelliJ proxy, see
`ServerMode::port_file_name` and `SideChannelEndpoint`). We send one secret
with every request and expect the other in every response, so no other
program on the machine can use the port or answer in the proxy's place.

This allows us to send LSP requests directly from the Java extension.
It's  a temporary workaround until `zed_extension_api`
provides the ability to send LSP requests directly.
 */

pub fn resolve_class_path(
    workspace: &str,
    args: Vec<Option<String>>,
) -> zed::Result<Vec<Vec<String>>> {
    execute_command(
        ServerMode::Jdtls,
        workspace,
        "vscode.java.resolveClasspath",
        Some(json!(args)),
    )
}

pub fn resolve_main_class(workspace: &str, args: Vec<String>) -> zed::Result<Vec<MainClassEntry>> {
    execute_command(
        ServerMode::Jdtls,
        workspace,
        "vscode.java.resolveMainClass",
        Some(json!(args)),
    )
}

/// Run `workspace/executeCommand` `command` on `server`'s proxy for
/// `workspace`; `arguments` is left out when `None`.
pub fn execute_command<T: DeserializeOwned>(
    server: ServerMode,
    workspace: &str,
    command: &str,
    arguments: Option<Value>,
) -> Result<T, String> {
    let mut params = json!({ "command": command });
    if let Some(arguments) = arguments {
        params["arguments"] = arguments;
    }
    request_to(server, workspace, "workspace/executeCommand", params)
}

/// Send a request to the JDTLS proxy of `workspace`.
pub fn request<T>(workspace: &str, method: &str, params: Value) -> Result<T, String>
where
    T: DeserializeOwned,
{
    request_to(ServerMode::Jdtls, workspace, method, params)
}

/// Send a request to the given server's proxy for `workspace`.
pub fn request_to<T>(
    server: ServerMode,
    workspace: &str,
    method: &str,
    params: Value,
) -> Result<T, String>
where
    T: DeserializeOwned,
{
    let endpoint = read_endpoint(server, workspace)?;

    let body = ProxyRequest {
        method: method.to_owned(),
        params,
    };

    let res = fetch(
        &HttpRequest::builder()
            .method(HttpMethod::Post)
            .url(format!("http://127.0.0.1:{}", endpoint.port))
            .header(REQUEST_TOKEN_HEADER, endpoint.request_token.as_str())
            .body(serde_json::to_string(&body).map_err(|err| err.to_string())?)
            .build()?,
    )
    .map_err(|err| format!("Failed to send request to LSP proxy: {err}"))?;

    if !is_from_proxy(&res, &endpoint) {
        return Err(format!(
            "The answer on the LSP proxy port did not come from the proxy: restart the {server:?} language server for this worktree"
        ));
    }

    let data: LspResponse<T> = serde_json::from_slice(&res.body)
        .map_err(|err| format!("Failed to parse response from LSP proxy: {err}"))?;

    match data {
        LspResponse::Success { result } => Ok(result),
        LspResponse::Error { error } => {
            Err(format!("{} {} {}", error.code, error.message, error.data))
        }
    }
}

/// Where the proxy of `server` for `workspace` listens, from its port file.
fn read_endpoint(server: ServerMode, workspace: &str) -> Result<SideChannelEndpoint, String> {
    let port_path = Path::new(PORT_FILE_DIR).join(server.port_file_name(workspace));

    if !fs::metadata(&port_path).is_ok_and(|file| file.is_file()) {
        return Err(format!(
            "Failed to find lsp port file: is the {server:?} language server running for this worktree?"
        ));
    }

    let content = fs::read(port_path)
        .map_err(|err| format!("Failed to read LSP proxy port from file: {err}"))?;
    parse_endpoint(&content).ok_or_else(|| {
        format!(
            "The LSP proxy port file is from another version: restart the {server:?} language server for this worktree"
        )
    })
}

fn parse_endpoint(content: &[u8]) -> Option<SideChannelEndpoint> {
    serde_json::from_slice(content).ok()
}

/// Whether `response` carries the reply secret of `endpoint`: after a proxy
/// was killed, its port file stays, and any program may listen on that port.
fn is_from_proxy(response: &HttpResponse, endpoint: &SideChannelEndpoint) -> bool {
    response.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case(REPLY_TOKEN_HEADER)
            && SideChannelEndpoint::same_token(&endpoint.reply_token, value)
    })
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum LspResponse<T> {
    Success { result: T },
    Error { error: LspError },
}

#[derive(Serialize, Deserialize)]
pub struct LspError {
    code: i64,
    message: String,
    #[serde(default)]
    data: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MainClassEntry {
    pub main_class: String,
    pub project_name: String,
    pub file_path: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_files_of_other_versions_are_not_endpoints() {
        let endpoint =
            parse_endpoint(br#"{"port":4711,"request_token":"request","reply_token":"reply"}"#)
                .expect("the proxy's port file");
        assert_eq!(endpoint.port, 4711);
        assert_eq!(parse_endpoint(b"4711"), None);
        assert_eq!(parse_endpoint(br#"{"port":4711}"#), None);
        assert_eq!(parse_endpoint(b""), None);
    }

    #[test]
    fn only_answers_with_the_reply_secret_are_from_the_proxy() {
        let endpoint = SideChannelEndpoint {
            port: 4711,
            request_token: "request".into(),
            reply_token: "reply".into(),
        };
        let answer = |headers: &[(&str, &str)]| HttpResponse {
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: Vec::new(),
        };
        assert!(is_from_proxy(
            &answer(&[
                ("content-type", "application/json"),
                ("x-java-proxy-reply", "reply")
            ]),
            &endpoint
        ));
        assert!(is_from_proxy(
            &answer(&[("X-Java-Proxy-Reply", "reply")]),
            &endpoint
        ));
        for headers in [
            &[][..],
            &[("x-java-proxy-reply", "request")],
            &[("x-java-proxy-reply", "")],
            &[("x-java-proxy-token", "reply")],
        ] {
            assert!(!is_from_proxy(&answer(headers), &endpoint), "{headers:?}");
        }
    }

    #[test]
    fn error_response_without_data_defaults_to_null() {
        let response: LspResponse<Vec<MainClassEntry>> = serde_json::from_str(
            r#"{
                "jsonrpc": "2.0",
                "id": "proxy-http-1",
                "error": {
                    "code": -32601,
                    "message": "No delegateCommandHandler for vscode.java.resolveMainClass"
                }
            }"#,
        )
        .expect("an LSP error response may omit data");

        let LspResponse::Error { error } = response else {
            panic!("expected an LSP error response");
        };
        assert_eq!(error.data, Value::Null);
        assert_eq!(error.code, -32601);
        assert_eq!(
            error.message,
            "No delegateCommandHandler for vscode.java.resolveMainClass"
        );
    }
}
