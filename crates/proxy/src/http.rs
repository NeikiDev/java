use serde::Serialize;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use crate::pending::PendingResponses;
use crate::stack_trace_links::{Resolve, StackTraceLinks, RESOLVE_COMMAND};
use proxy_common::contract::ProxyRequest;
use proxy_common::{send_cancel, send_lsp};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);
/// How long debug output waits for the server to place its stack frames.
const STACK_TRACE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a client may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest request body accepted (the extension's requests are a few KB).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// How long to wait for the server's answer: commands that wait for a
/// project import or a build get longer.
fn timeout_for(request: &ProxyRequest) -> Duration {
    if request.method != "workspace/executeCommand" {
        return DEFAULT_TIMEOUT;
    }
    match request.params["command"].as_str() {
        Some("java.project.getAll" | "start_debug_server" | "intellij.jvm.discoverTestsInFile") => {
            STARTUP_TIMEOUT
        }
        Some(
            "vscode.java.buildWorkspace"
            | "java.reloadBundles"
            | "vscode.java.test.findTestTypesAndMethods"
            | "vscode.java.test.junit.argument"
            | "intellij.build"
            | "intellij.jvm.resolveTestLaunch",
        ) => BUILD_TIMEOUT,
        _ => DEFAULT_TIMEOUT,
    }
}

#[derive(Serialize)]
struct LspRequest {
    jsonrpc: &'static str,
    id: Value,
    method: String,
    params: Value,
}

/// How the proxy talks to the server: requests are written to its stdin
/// with proxy-owned ids, and their responses are routed back via `pending`.
pub struct LspChannel<W> {
    pub writer: Arc<Mutex<W>>,
    pub pending: Arc<PendingResponses>,
    pub counter: Arc<AtomicU64>,
    pub owned_id_prefix: Arc<str>,
}

impl<W> Clone for LspChannel<W> {
    fn clone(&self) -> Self {
        Self {
            writer: Arc::clone(&self.writer),
            pending: Arc::clone(&self.pending),
            counter: Arc::clone(&self.counter),
            owned_id_prefix: Arc::clone(&self.owned_id_prefix),
        }
    }
}

pub fn handle_http<W: Write + Send + 'static>(
    mut stream: std::net::TcpStream,
    channel: LspChannel<W>,
) {
    if stream.set_read_timeout(Some(READ_TIMEOUT)).is_err() {
        return;
    }
    let mut reader = BufReader::new(&stream);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }

    if !request_line.starts_with("POST") {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n");
        return;
    }

    let Some(head) = read_head(&mut reader) else {
        return;
    };
    if head.untrusted {
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        return;
    }
    if head.content_length > MAX_BODY_BYTES {
        let _ = stream.write_all(b"HTTP/1.1 413 Payload Too Large\r\n\r\n");
        return;
    }

    let mut body = vec![0u8; head.content_length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }

    let req: ProxyRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return;
        }
    };

    if req.method == "zed/javaTestRunner/start" {
        let result = req.params["adapterPort"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid DAP port")
            })
            .and_then(crate::test_runner::start);
        let response = match result {
            Ok((dap_port, result_port)) => serde_json::json!({
                "result": { "dapPort": dap_port, "resultPort": result_port }
            }),
            Err(error) => serde_json::json!({
                "error": { "code": -32603, "message": error.to_string() }
            }),
        };
        write_response(&mut stream, &response);
        return;
    }

    let timeout = timeout_for(&req);
    let debug_server_params = (req.method == "workspace/executeCommand"
        && req.params["command"] == "start_debug_server")
        .then(|| req.params.clone());
    let response = channel.send_request(req.method, req.params, timeout);
    let response = match debug_server_params {
        Some(params) => relay_debug_server(response, params, channel),
        None => response,
    };
    write_response(&mut stream, &response);
}

/// What the side channel needs from a request's headers.
#[derive(Debug, Default, PartialEq, Eq)]
struct RequestHead {
    content_length: usize,
    /// The request did not come from the extension: a web page (browsers
    /// send `Origin` with every cross-site POST) or a DNS-rebound host name.
    /// Either could otherwise make the server run commands.
    untrusted: bool,
}

/// Read the header lines up to the blank line; `None` if the peer went away.
fn read_head(reader: &mut impl BufRead) -> Option<RequestHead> {
    let mut head = RequestHead::default();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim();
        if line.is_empty() {
            return Some(head);
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => head.content_length = value.parse().unwrap_or(0),
            "origin" => head.untrusted = true,
            "host" => head.untrusted |= !is_loopback_host(value),
            _ => {}
        }
    }
}

/// Whether a `Host` header names this machine's loopback interface.
fn is_loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|loopback| name.eq_ignore_ascii_case(loopback))
}

impl<W> LspChannel<W> {
    /// A new id for a request of the proxy, `<owned prefix><kind>-<n>`.
    pub fn next_id(&self, kind: &str) -> Value {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed);
        Value::String(format!("{}{kind}-{seq}", self.owned_id_prefix))
    }
}

impl<W: Write> LspChannel<W> {
    /// Send an LSP request into the server's stdin and wait for its response
    /// (or a timeout/write-failure error response).
    pub fn send_request(&self, method: String, params: Value, timeout: Duration) -> Value {
        let id = self.next_id("http");
        let rx = self.pending.register(id.clone());

        let lsp_req = LspRequest {
            jsonrpc: "2.0",
            id: id.clone(),
            method,
            params,
        };
        if !send_lsp(&self.writer, &lsp_req) {
            self.pending.remove(&id);
            return serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32603,
                    "message": "Failed to write request to language server."
                }
            });
        }
        rx.recv_timeout(timeout).unwrap_or_else(|_| {
            self.pending.remove(&id);
            send_cancel(&self.writer, &id);

            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32803,
                    "message": format!(
                        "Request to language server timed out after {}ms.",
                        timeout.as_millis()
                    )
                }
            })
        })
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

fn write_response(stream: &mut std::net::TcpStream, response: &Value) {
    let resp_body = serde_json::to_vec(response).unwrap();
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        resp_body.len()
    );
    let _ = stream.write_all(http_resp.as_bytes());
    let _ = stream.write_all(&resp_body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tcp::connected_streams;
    use proxy_common::{parse_lsp_content, LspReader};
    use serde_json::json;
    use std::{
        net::TcpStream,
        thread::{self, JoinHandle},
    };

    struct HttpExchange {
        client: TcpStream,
        lsp: LspReader<TcpStream>,
        pending: Arc<PendingResponses>,
        handler: JoinHandle<()>,
    }

    impl HttpExchange {
        fn start(method: &str, params: Value) -> Self {
            let (mut client, server) = connected_streams();
            let (writer, lsp) = connected_streams();
            let pending = Arc::new(PendingResponses::new());
            let handler_pending = pending.clone();
            let handler = thread::spawn(move || {
                let channel = LspChannel {
                    writer: Arc::new(Mutex::new(writer)),
                    pending: handler_pending,
                    counter: Arc::new(AtomicU64::new(1)),
                    owned_id_prefix: "test-".into(),
                };
                handle_http(server, channel);
            });
            let body = json!({ "method": method, "params": params }).to_string();
            write!(
                client,
                "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();

            Self {
                client,
                lsp: LspReader::new(lsp),
                pending,
                handler,
            }
        }

        fn next_lsp_message(&mut self) -> Value {
            let message = self.lsp.read_message().unwrap().unwrap();
            parse_lsp_content(&message).unwrap()
        }

        fn finish(mut self) -> Value {
            let mut response = String::new();
            self.client.read_to_string(&mut response).unwrap();
            self.handler.join().unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 OK"));
            serde_json::from_str(body).unwrap()
        }
    }

    #[test]
    fn build_succeeding_after_the_default_timeout_returns_success() {
        let mut exchange = HttpExchange::start(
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
        let mut exchange = HttpExchange::start(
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

    fn head_of(headers: &str) -> RequestHead {
        read_head(&mut format!("{headers}\r\n").as_bytes()).unwrap()
    }

    #[test]
    fn extension_requests_are_trusted() {
        for host in [
            "localhost:4711",
            "127.0.0.1:4711",
            "[::1]:4711",
            "LOCALHOST",
        ] {
            assert_eq!(
                head_of(&format!("Host: {host}\r\nContent-Length: 12\r\n")),
                RequestHead {
                    content_length: 12,
                    untrusted: false
                }
            );
        }
        assert!(!head_of("content-length:3\r\n").untrusted);
    }

    #[test]
    fn browser_and_rebound_requests_are_untrusted() {
        assert!(head_of("Host: localhost:4711\r\nOrigin: https://evil.example\r\n").untrusted);
        assert!(head_of("Host: localhost:4711\r\norigin:null\r\n").untrusted);
        assert!(head_of("Host: evil.example:4711\r\n").untrusted);
        assert!(head_of("Host: localhost.evil.example\r\n").untrusted);
    }

    #[test]
    fn untrusted_and_oversized_requests_never_reach_the_server() {
        for (headers, status) in [
            (
                "Origin: https://evil.example\r\nContent-Length: 2\r\n",
                "403",
            ),
            (
                &format!("Content-Length: {}\r\n", MAX_BODY_BYTES + 1),
                "413",
            ),
        ] {
            let (mut client, server) = connected_streams();
            let (writer, lsp) = connected_streams();
            let handler = thread::spawn(move || {
                let channel = LspChannel {
                    writer: Arc::new(Mutex::new(writer)),
                    pending: Arc::new(PendingResponses::new()),
                    counter: Arc::new(AtomicU64::new(1)),
                    owned_id_prefix: "test-".into(),
                };
                handle_http(server, channel);
            });
            write!(client, "POST / HTTP/1.1\r\n{headers}\r\n{{}}").unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            handler.join().unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{response}"
            );

            let mut forwarded = Vec::new();
            let mut lsp = lsp;
            lsp.read_to_end(&mut forwarded).unwrap();
            assert!(forwarded.is_empty());
        }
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
