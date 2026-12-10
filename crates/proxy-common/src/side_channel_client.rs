//! A native client of a proxy's side channel ([`crate::side_channel`]), for
//! programs that run next to the proxy, such as the agent tools of
//! `intellij-lsp-proxy`. It finds the proxy of a worktree through its port
//! file and reads that file again for every request, so a proxy that starts
//! later or restarts is found. Like the extension (`src/lsp.rs`), it sends
//! the request token and accepts only answers that carry the reply token.

use serde_json::Value;
use std::{
    fmt, fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::Duration,
};

use crate::contract::{
    ProxyRequest, ServerMode, SideChannelEndpoint, PORT_FILE_DIR, REPLY_TOKEN_HEADER,
    REQUEST_TOKEN_HEADER,
};

/// How long a connection to the proxy may take on the loopback interface.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Time on top of the proxy's own wait for the server, for the answer to
/// arrive.
const ANSWER_MARGIN: Duration = Duration::from_secs(5);
/// Largest answer read from the proxy.
const MAX_ANSWER_BYTES: u64 = 64 * 1024 * 1024;

/// Why a request did not get the server's result.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    /// No proxy runs for the worktree: no port file, or nothing listens on
    /// its port.
    NotRunning,
    /// Something answered on the port, but not the proxy that wrote the port
    /// file.
    Foreign,
    /// The server answered with a JSON-RPC error.
    Server(String),
    /// The exchange broke off or the answer was not JSON-RPC.
    Failed(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => write!(f, "no language server proxy runs for this folder"),
            Self::Foreign => write!(f, "the answer did not come from the language server proxy"),
            Self::Server(message) => write!(f, "the language server answered: {message}"),
            Self::Failed(message) => write!(f, "the request to the proxy failed: {message}"),
        }
    }
}

/// The side channel of one server's proxy for one worktree.
pub struct SideChannelClient {
    port_file: PathBuf,
}

impl SideChannelClient {
    /// The client of `mode`'s proxy for `workspace`, whose port file is in
    /// the extension's work directory `workdir`.
    pub fn new(workdir: &Path, mode: ServerMode, workspace: &str) -> Self {
        let port_file = workdir
            .join(PORT_FILE_DIR)
            .join(mode.port_file_name(workspace));
        Self { port_file }
    }

    /// Where the proxy listens now, from its port file.
    pub fn endpoint(&self) -> Option<SideChannelEndpoint> {
        let content = fs::read(&self.port_file).ok()?;
        serde_json::from_slice(&content).ok()
    }

    /// Send an LSP request through the proxy and return the server's result.
    /// `timeout` is how long the proxy waits for the server.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let endpoint = self.endpoint().ok_or(ClientError::NotRunning)?;
        let body = serde_json::to_vec(&ProxyRequest {
            method: method.to_string(),
            params,
        })
        .map_err(|error| ClientError::Failed(error.to_string()))?;
        let answer = exchange(&endpoint, &body, timeout + ANSWER_MARGIN)?;
        let response = parse_answer(&answer, &endpoint.reply_token)?;
        into_result(response)
    }
}

fn exchange(
    endpoint: &SideChannelEndpoint,
    body: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, ClientError> {
    let address = SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(|_| ClientError::NotRunning)?;
    send_and_read(stream, endpoint, body, timeout)
        .map_err(|error| ClientError::Failed(error.to_string()))
}

fn send_and_read(
    mut stream: TcpStream,
    endpoint: &SideChannelEndpoint,
    body: &[u8],
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut request = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{REQUEST_TOKEN_HEADER}: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        endpoint.port,
        endpoint.request_token,
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    stream.write_all(&request)?;
    stream.flush()?;
    let mut answer = Vec::new();
    stream.take(MAX_ANSWER_BYTES).read_to_end(&mut answer)?;
    Ok(answer)
}

/// The JSON-RPC response in an HTTP answer that carries `reply_token`.
fn parse_answer(answer: &[u8], reply_token: &str) -> Result<Value, ClientError> {
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(ClientError::Foreign)?;
    let head = String::from_utf8_lossy(&answer[..split]);
    if !carries_reply_token(&head, reply_token) {
        return Err(ClientError::Foreign);
    }
    let status = head.lines().next().unwrap_or_default();
    if !status.starts_with("HTTP/1.1 200") {
        return Err(ClientError::Failed(status.to_string()));
    }
    serde_json::from_slice(&answer[split + 4..])
        .map_err(|error| ClientError::Failed(format!("invalid answer: {error}")))
}

fn carries_reply_token(head: &str, reply_token: &str) -> bool {
    head.lines().skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case(REPLY_TOKEN_HEADER)
            && SideChannelEndpoint::same_token(reply_token, value.trim())
    })
}

fn into_result(mut response: Value) -> Result<Value, ClientError> {
    if let Some(error) = response.get("error") {
        let message = error["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        return Err(ClientError::Server(message));
    }
    match response.get_mut("result") {
        Some(result) => Ok(result.take()),
        None => Err(ClientError::Failed("an answer without a result".into())),
    }
}

/// Test helper: a stand-in proxy that publishes a port file and answers its
/// side channel, for the tests of the side channel's clients.
#[cfg(any(test, feature = "test-util"))]
pub mod fake {
    use super::*;
    use crate::{side_channel::handle_http, test_util::unique_temp_dir};
    use std::{net::TcpListener, sync::Arc, thread};

    /// The worktree the stand-in proxies serve.
    pub const WORKSPACE: &str = "/projects/demo";

    /// A proxy for [`WORKSPACE`] that answers every request with `answer`,
    /// in a fresh work directory. It runs until the test ends.
    pub struct FakeProxy {
        pub workdir: PathBuf,
        pub endpoint: SideChannelEndpoint,
    }

    impl FakeProxy {
        pub fn start(answer: impl Fn(ProxyRequest) -> Value + Send + Sync + 'static) -> Self {
            Self::start_in(unique_temp_dir("fake-proxy"), answer)
        }

        /// A proxy that replaces the one whose port file is in `workdir`,
        /// as after a restart.
        pub fn start_in(
            workdir: PathBuf,
            answer: impl Fn(ProxyRequest) -> Value + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = SideChannelEndpoint {
                port: listener.local_addr().unwrap().port(),
                request_token: "request-secret".into(),
                reply_token: "reply-secret".into(),
            };
            write_port_file(&workdir, &endpoint);
            let answer = Arc::new(answer);
            let served = endpoint.clone();
            thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let answer = Arc::clone(&answer);
                    handle_http(stream, &served, |request| answer(request));
                }
            });
            Self { workdir, endpoint }
        }

        /// A client of this proxy.
        pub fn client(&self) -> SideChannelClient {
            SideChannelClient::new(&self.workdir, ServerMode::Intellij, WORKSPACE)
        }
    }

    /// Publish `endpoint` as the IntelliJ proxy of [`WORKSPACE`].
    pub fn write_port_file(workdir: &Path, endpoint: &SideChannelEndpoint) {
        let dir = workdir.join(PORT_FILE_DIR);
        fs::create_dir_all(&dir).unwrap();
        let name = ServerMode::Intellij.port_file_name(WORKSPACE);
        fs::write(dir.join(name), serde_json::to_vec(endpoint).unwrap()).unwrap();
    }

    /// A JSON-RPC response with `result`, as the proxy sends it.
    pub fn result(result: Value) -> Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": "test-http-1", "result": result })
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{result, write_port_file, FakeProxy, WORKSPACE};
    use super::*;
    use crate::test_util::unique_temp_dir;
    use serde_json::json;
    use std::{net::TcpListener, thread};

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn requests_reach_the_server_and_return_its_result() {
        let proxy = FakeProxy::start(|request| {
            assert_eq!(request.method, "workspace/executeCommand");
            result(json!({ "echo": request.params["command"] }))
        });
        let answer = proxy.client().request(
            "workspace/executeCommand",
            json!({ "command": "list" }),
            WAIT,
        );
        assert_eq!(answer, Ok(json!({ "echo": "list" })));
    }

    #[test]
    fn server_errors_are_reported_with_their_message() {
        let proxy = FakeProxy::start(
            |_| json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32601, "message": "unknown command" } }),
        );
        let answer = proxy.client().request("m", json!({}), WAIT);
        assert_eq!(answer, Err(ClientError::Server("unknown command".into())));
    }

    #[test]
    fn without_a_port_file_or_a_listener_no_proxy_runs() {
        let workdir = unique_temp_dir("no-proxy");
        let client = SideChannelClient::new(&workdir, ServerMode::Intellij, WORKSPACE);
        assert_eq!(
            client.request("m", json!({}), WAIT),
            Err(ClientError::NotRunning)
        );

        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let endpoint = SideChannelEndpoint {
            port,
            request_token: "a".into(),
            reply_token: "b".into(),
        };
        write_port_file(&workdir, &endpoint);
        assert_eq!(
            client.request("m", json!({}), WAIT),
            Err(ClientError::NotRunning)
        );
        fs::write(
            workdir
                .join(PORT_FILE_DIR)
                .join(ServerMode::Intellij.port_file_name(WORKSPACE)),
            "4711",
        )
        .unwrap();
        assert_eq!(client.endpoint(), None);
        fs::remove_dir_all(&workdir).unwrap();
    }

    #[test]
    fn answers_without_the_reply_token_are_refused() {
        let workdir = unique_temp_dir("foreign-proxy");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = SideChannelEndpoint {
            port: listener.local_addr().unwrap().port(),
            request_token: "request-secret".into(),
            reply_token: "reply-secret".into(),
        };
        write_port_file(&workdir, &endpoint);
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.ends_with(b"}}") {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
            }
            let body = r#"{"jsonrpc":"2.0","id":1,"result":"forged"}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{REPLY_TOKEN_HEADER}: guessed\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        });
        let client = SideChannelClient::new(&workdir, ServerMode::Intellij, WORKSPACE);
        assert_eq!(
            client.request("m", json!({}), WAIT),
            Err(ClientError::Foreign)
        );
        fs::remove_dir_all(&workdir).unwrap();
    }

    #[test]
    fn a_wrong_request_token_is_turned_away_by_the_proxy() {
        let proxy = FakeProxy::start(|_| panic!("the request must not be answered"));
        let mut endpoint = proxy.endpoint.clone();
        endpoint.request_token = "guessed".into();
        write_port_file(&proxy.workdir, &endpoint);
        assert_eq!(
            proxy.client().request("m", json!({}), WAIT),
            Err(ClientError::Foreign)
        );
    }

    #[test]
    fn only_the_reply_header_with_the_token_counts() {
        let head = |line: &str| format!("HTTP/1.1 200 OK\r\n{line}");
        assert!(carries_reply_token(
            &head("x-java-proxy-reply: secret"),
            "secret"
        ));
        assert!(!carries_reply_token(
            &head("X-Java-Proxy-Token: secret"),
            "secret"
        ));
        assert!(!carries_reply_token(
            &head("X-Java-Proxy-Reply: secret2"),
            "secret"
        ));
        assert!(!carries_reply_token("X-Java-Proxy-Reply: secret", "secret"));
    }
}
