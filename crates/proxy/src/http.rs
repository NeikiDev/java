//! JDTLS side-channel requests: the extension's class-path, main-class,
//! build and debug-session queries, and the test runner the proxy starts
//! itself.

use serde_json::Value;
use std::{io::Write, time::Duration};

use proxy_common::contract::ProxyRequest;
use proxy_common::side_channel::{LspChannel, DEFAULT_TIMEOUT};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);

/// How long to wait for the server's answer: commands that wait for a
/// project import or a build get longer.
fn timeout_for(request: &ProxyRequest) -> Duration {
    if request.method != "workspace/executeCommand" {
        return DEFAULT_TIMEOUT;
    }
    match request.params["command"].as_str() {
        Some("java.project.getAll") => STARTUP_TIMEOUT,
        Some(
            "vscode.java.buildWorkspace"
            | "java.reloadBundles"
            | "vscode.java.test.findTestTypesAndMethods"
            | "vscode.java.test.junit.argument",
        ) => BUILD_TIMEOUT,
        _ => DEFAULT_TIMEOUT,
    }
}

/// The response to one request of the extension.
pub fn answer<W: Write>(request: ProxyRequest, channel: &LspChannel<W>) -> Value {
    if request.method == "zed/javaTestRunner/start" {
        let result = request.params["adapterPort"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid DAP port")
            })
            .and_then(crate::test_runner::start);
        return match result {
            Ok((dap_port, result_port)) => serde_json::json!({
                "result": { "dapPort": dap_port, "resultPort": result_port }
            }),
            Err(error) => serde_json::json!({
                "error": { "code": -32603, "message": error.to_string() }
            }),
        };
    }
    let timeout = timeout_for(&request);
    channel.send_request(request.method, request.params, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::side_channel::exchange::HttpExchange;
    use serde_json::json;
    use std::thread;

    fn start(method: &str, params: Value) -> HttpExchange {
        HttpExchange::start(method, params, |request, channel| answer(request, &channel))
    }

    #[test]
    fn build_succeeding_after_the_default_timeout_returns_success() {
        let mut exchange = start(
            "workspace/executeCommand",
            json!({
                "command": "vscode.java.buildWorkspace",
                "arguments": ["{\"mainClass\":\"example.Main\",\"isFullBuild\":false}"],
            }),
        );
        let request = exchange.next_lsp_message();

        thread::sleep(DEFAULT_TIMEOUT + Duration::from_secs(1));
        let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": 1 });
        assert!(exchange.pending.route(response.clone()).is_none());

        assert_eq!(exchange.finish(), response);
    }

    #[test]
    fn ordinary_request_timeout_cancels_the_request_and_reports_its_duration() {
        let mut exchange = start(
            "workspace/executeCommand",
            json!({ "command": "vscode.java.resolveMainMethod" }),
        );
        let request = exchange.next_lsp_message();

        let cancellation = exchange.next_lsp_message();
        let response = exchange.finish();

        assert_eq!(cancellation["method"], "$/cancelRequest");
        assert_eq!(cancellation["params"]["id"], request["id"]);
        assert_eq!(response["id"], request["id"]);
        assert_eq!(response["error"]["code"], -32803);
        assert_eq!(
            response["error"]["message"],
            "Request to language server timed out after 5000ms."
        );
    }

    #[test]
    fn build_command_in_another_method_keeps_the_default_timeout() {
        let request = ProxyRequest {
            method: "textDocument/hover".into(),
            params: json!({ "command": "vscode.java.buildWorkspace" }),
        };

        assert_eq!(timeout_for(&request), DEFAULT_TIMEOUT);
    }
}
