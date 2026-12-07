//! The proxy's side channel: the extension (`src/lsp.rs`) sends LSP
//! requests over loopback HTTP, and the proxy passes them to the server with
//! ids of its own. Which requests a proxy answers itself, and how long it
//! waits for the server, is up to each proxy.

use serde::Serialize;
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use crate::{contract::ProxyRequest, pending::PendingResponses, send_cancel, send_lsp};

/// How long an ordinary request waits for the server.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a client may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest request body accepted (the extension's requests are a few KB).
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Room reserved for a request body before it arrives.
const BODY_CAPACITY: usize = 64 * 1024;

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

/// Read one request from the extension, have `answer` produce the response,
/// and send it back. Requests from anywhere but the extension, and oversized
/// ones, never reach `answer`.
pub fn handle_http(mut stream: TcpStream, answer: impl FnOnce(ProxyRequest) -> Value) {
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

    // Grows with what arrives, so a large Content-Length alone reserves no
    // memory.
    let mut body = Vec::with_capacity(head.content_length.min(BODY_CAPACITY));
    let read = (&mut reader)
        .take(head.content_length as u64)
        .read_to_end(&mut body);
    if read.is_err() || body.len() != head.content_length {
        return;
    }

    let req: ProxyRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return;
        }
    };

    let response = answer(req);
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

fn write_response(stream: &mut TcpStream, response: &Value) {
    let resp_body = serde_json::to_vec(response).unwrap();
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        resp_body.len()
    );
    let _ = stream.write_all(http_resp.as_bytes());
    let _ = stream.write_all(&resp_body);
}

/// Test helper: one side-channel exchange between a stand-in extension and
/// a stand-in server, for the proxies' own tests.
#[cfg(any(test, feature = "test-util"))]
pub mod exchange {
    use super::*;
    use crate::{parse_lsp_content, tcp::connected_streams, LspReader};
    use std::thread::{self, JoinHandle};

    pub struct HttpExchange {
        client: TcpStream,
        lsp: LspReader<TcpStream>,
        pub pending: Arc<PendingResponses>,
        handler: JoinHandle<()>,
    }

    impl HttpExchange {
        /// Send `method` with `params` to a proxy that answers with
        /// `answer`; the server's side is read with
        /// [`Self::next_lsp_message`].
        pub fn start(
            method: &str,
            params: Value,
            answer: impl FnOnce(ProxyRequest, LspChannel<TcpStream>) -> Value + Send + 'static,
        ) -> Self {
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
                handle_http(server, |request| answer(request, channel));
            });
            let body = serde_json::json!({ "method": method, "params": params }).to_string();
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

        /// The next request the proxy wrote to the server.
        pub fn next_lsp_message(&mut self) -> Value {
            let message = self.lsp.read_message().unwrap().unwrap();
            parse_lsp_content(&message).unwrap()
        }

        /// The response the extension got.
        pub fn finish(mut self) -> Value {
            let mut response = String::new();
            self.client.read_to_string(&mut response).unwrap();
            self.handler.join().unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 OK"));
            serde_json::from_str(body).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::exchange::HttpExchange;
    use super::*;
    use crate::tcp::connected_streams;
    use serde_json::json;
    use std::thread;

    #[test]
    fn request_timeout_cancels_the_request_and_reports_its_duration() {
        let mut exchange = HttpExchange::start(
            "workspace/executeCommand",
            json!({ "command": "some.command" }),
            |request, channel| {
                channel.send_request(request.method, request.params, Duration::from_millis(300))
            },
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
            "Request to language server timed out after 300ms."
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
            let handler = thread::spawn(move || {
                handle_http(server, |_| panic!("the request must not be answered"));
            });
            write!(client, "POST / HTTP/1.1\r\n{headers}\r\n{{}}").unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            handler.join().unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{response}"
            );
        }
    }

    #[test]
    fn bodies_are_read_whole_or_not_at_all() {
        // Larger than the room reserved up front: still read completely.
        let large = json!({ "method": "m", "params": { "text": "x".repeat(3 * BODY_CAPACITY) } })
            .to_string();
        let (mut client, server) = connected_streams();
        let handler = thread::spawn(move || {
            handle_http(server, |request| {
                assert_eq!(
                    request.params["text"].as_str().unwrap().len(),
                    3 * BODY_CAPACITY
                );
                json!({ "result": true })
            });
        });
        write!(
            client,
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{large}",
            large.len()
        )
        .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        handler.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");

        // Shorter than announced: the client went away, nothing is answered.
        let (mut client, server) = connected_streams();
        let handler = thread::spawn(move || {
            handle_http(server, |_| panic!("a cut-off request must not be answered"));
        });
        write!(
            client,
            "POST / HTTP/1.1\r\nContent-Length: 1000\r\n\r\n{{}}"
        )
        .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        handler.join().unwrap();
        assert!(response.is_empty(), "{response}");
    }
}
