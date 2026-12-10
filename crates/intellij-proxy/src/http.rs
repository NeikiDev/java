//! IntelliJ side-channel requests: the extension's build, test and debug
//! commands, and the agent tools (`agent_tools`). `start_debug_server` gets
//! the debug relay in front of the server's debugger.

use serde_json::Value;
use std::{io::Write, time::Duration};

use crate::stack_trace_links::{Resolve, StackTraceLinks, RESOLVE_COMMAND};
use proxy_common::contract::{ProxyRequest, LIST_AGENT_TOOLS_COMMAND, RUN_AGENT_TOOL_COMMAND};
use proxy_common::side_channel::{LspChannel, DEFAULT_TIMEOUT};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);
/// How long debug output waits for the server to place its stack frames.
const STACK_TRACE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for the server's answer: commands that wait for a
/// project import or a build get longer, and so do agent tools, which may
/// search the whole project or run a program.
pub fn timeout_for(request: &ProxyRequest) -> Duration {
    if request.method != "workspace/executeCommand" {
        return DEFAULT_TIMEOUT;
    }
    match request.params["command"].as_str() {
        Some("start_debug_server" | "intellij.jvm.discoverTestsInFile") => STARTUP_TIMEOUT,
        Some(LIST_AGENT_TOOLS_COMMAND) => STARTUP_TIMEOUT,
        Some("intellij.build" | "intellij.jvm.resolveTestLaunch") => BUILD_TIMEOUT,
        Some(RUN_AGENT_TOOL_COMMAND) => BUILD_TIMEOUT,
        _ => DEFAULT_TIMEOUT,
    }
}

/// The response to one request of the extension.
pub fn answer<W: Write + Send + 'static>(request: ProxyRequest, channel: LspChannel<W>) -> Value {
    let timeout = timeout_for(&request);
    let debug_server_params = (request.method == "workspace/executeCommand"
        && request.params["command"] == "start_debug_server")
        .then(|| request.params.clone());
    let response = channel.send_request(request.method, request.params, timeout);
    match debug_server_params {
        Some(params) => relay_debug_server(response, params, channel),
        None => response,
    }
}

fn result_port(response: &Value) -> Option<u16> {
    response["result"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
}

/// Put the IntelliJ debugger behind [`crate::dap_relay`], which rewrites its
/// URI source paths into the file paths Zed needs: the editor is handed the
/// relay's port instead of the adapter's. Zed restarts a session by
/// reconnecting to that same port, so the relay asks the server for a fresh
/// debug server (re-sending this request) for every later connection.
fn relay_debug_server<W: Write + Send + 'static>(
    mut response: Value,
    params: Value,
    channel: LspChannel<W>,
) -> Value {
    let Some(adapter_port) = result_port(&response) else {
        return response;
    };
    let links = StackTraceLinks::new(stack_trace_resolver(channel.clone()));
    let reopen = move || {
        let response = channel.send_request(
            "workspace/executeCommand".into(),
            params.clone(),
            STARTUP_TIMEOUT,
        );
        result_port(&response).ok_or_else(|| {
            std::io::Error::other(format!(
                "start_debug_server failed: {}",
                response.get("error").unwrap_or(&Value::Null)
            ))
        })
    };
    match crate::dap_relay::start(adapter_port, reopen, Some(links)) {
        Ok(relay_port) => response["result"] = relay_port.into(),
        Err(error) => {
            crate::lsp_warn!("Cannot start the debug relay, connecting directly: {error}");
        }
    }
    response
}

/// Resolves stack trace lines with the server, for [`StackTraceLinks`].
fn stack_trace_resolver<W: Write + Send + 'static>(channel: LspChannel<W>) -> Resolve {
    Box::new(move |lines| {
        let params = serde_json::json!({
            "command": RESOLVE_COMMAND,
            "arguments": [{ "lines": lines }],
        });
        let mut response = channel.send_request(
            "workspace/executeCommand".into(),
            params,
            STACK_TRACE_TIMEOUT,
        );
        match response.get_mut("result")?.take() {
            Value::Array(results) => Some(results),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn debug_and_build_commands_wait_longer() {
        let command = |name: &str| ProxyRequest {
            method: "workspace/executeCommand".into(),
            params: json!({ "command": name }),
        };
        assert_eq!(timeout_for(&command("start_debug_server")), STARTUP_TIMEOUT);
        assert_eq!(timeout_for(&command("intellij.build")), BUILD_TIMEOUT);
        assert_eq!(timeout_for(&command("intellij.hover")), DEFAULT_TIMEOUT);
        assert_eq!(timeout_for(&command("list-mcp-tools")), STARTUP_TIMEOUT);
        assert_eq!(timeout_for(&command("run-mcp-tool")), BUILD_TIMEOUT);
    }
}
