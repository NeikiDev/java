//! The context server (MCP over stdio) that gives Zed's AI agent the tools
//! the IntelliJ server offers to agents (see `server_tools`).
//!
//! Zed starts it once per project as `intellij-lsp-proxy --agent-tools
//! <workdir> [--all-tools]`, in the project's folder. It keeps no
//! connection of its own: every request finds the IntelliJ proxy of that
//! folder through its port file in `<workdir>` and goes through the proxy's
//! side channel, so a server that starts later or restarts is picked up.
//! Without a running proxy it lists no tools and answers calls with an error
//! that says how to start one. Zed asks for the tool list once, usually
//! before the server runs, so a watcher looks at the proxy every few seconds
//! and tells Zed when the list changed (`notifications/tools/list_changed`).
//!
//! Only the parts of MCP Zed needs are spoken: `initialize`, `ping`,
//! `tools/list` and `tools/call`, one JSON-RPC message per line. Tool calls
//! run on threads of their own, so a long one does not hold up the others.

use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    process,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::server_tools::ServerTools;
use proxy_common::contract::{ServerMode, SideChannelEndpoint, ALL_AGENT_TOOLS_ARG};
use proxy_common::side_channel_client::SideChannelClient;

/// The protocol version answered when the client names none.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// How often the watcher looks for a proxy that started, stopped or
/// restarted.
const WATCH_INTERVAL: Duration = Duration::from_secs(10);

const PARSE_ERROR: i64 = -32700;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Run the context server for the current folder until Zed closes stdin.
/// `args` are those after `--agent-tools`.
pub fn main(args: &[String]) -> ! {
    let Some(workdir) = args.first() else {
        eprintln!("Usage: intellij-lsp-proxy --agent-tools <workdir> [{ALL_AGENT_TOOLS_ARG}]");
        process::exit(1);
    };
    let all_tools = args.get(1).is_some_and(|arg| arg == ALL_AGENT_TOOLS_ARG);
    let workspace = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let client = SideChannelClient::new(&PathBuf::from(workdir), ServerMode::Intellij, &workspace);
    let tools = Arc::new(ServerTools::new(client, all_tools));
    let output = McpOutput::new(Box::new(io::stdout()));
    let initialized = Arc::new(AtomicBool::new(false));

    thread::spawn({
        let output = output.clone();
        let tools = Arc::clone(&tools);
        let initialized = Arc::clone(&initialized);
        move || watch(output, &tools, &initialized)
    });
    serve(io::stdin().lock(), &output, &tools, &initialized);
    process::exit(0);
}

/// Where the messages to Zed go, one line each, from any thread.
#[derive(Clone)]
struct McpOutput(Arc<Mutex<Box<dyn Write + Send>>>);

impl McpOutput {
    fn new(writer: Box<dyn Write + Send>) -> Self {
        Self(Arc::new(Mutex::new(writer)))
    }

    fn send(&self, message: &Value) {
        let mut writer = self.0.lock().unwrap();
        let _ = writeln!(writer, "{message}");
        let _ = writer.flush();
    }
}

/// Answer Zed's messages from `input` until it closes; tool calls that are
/// still running are waited for.
fn serve(
    input: impl BufRead,
    output: &McpOutput,
    tools: &Arc<ServerTools>,
    initialized: &AtomicBool,
) {
    let mut calls: Vec<JoinHandle<()>> = Vec::new();
    for line in input.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                output.send(&error_response(
                    Value::Null,
                    PARSE_ERROR,
                    &error.to_string(),
                ));
                continue;
            }
        };
        if message["method"] == "tools/call" {
            let (output, tools) = (output.clone(), Arc::clone(tools));
            calls.push(thread::spawn(move || {
                if let Some(response) = answer(&message, &tools) {
                    output.send(&response);
                }
            }));
            continue;
        }
        if let Some(response) = answer(&message, tools) {
            output.send(&response);
        }
        if message["method"] == "notifications/initialized" {
            initialized.store(true, Ordering::Relaxed);
        }
    }
    for call in calls {
        let _ = call.join();
    }
}

/// The response to one message; `None` for notifications and responses.
fn answer(message: &Value, tools: &ServerTools) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message["method"].as_str()?;
    let params = &message["params"];
    let result = match method {
        "initialize" => initialize(params),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools.list().unwrap_or_default() }),
        "tools/call" => return Some(call_tool(id, params, tools)),
        _ => return Some(error_response(id, METHOD_NOT_FOUND, "Method not found")),
    };
    Some(success_response(id, result))
}

fn initialize(params: &Value) -> Value {
    let version = params["protocolVersion"]
        .as_str()
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": true } },
        "serverInfo": { "name": "intellij-tools", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Tools of the IntelliJ language server of this project. They work \
            while the `intellij` language server runs for the project.",
    })
}

fn call_tool(id: Value, params: &Value, tools: &ServerTools) -> Value {
    let Some(name) = params["name"].as_str() else {
        return error_response(id, INVALID_PARAMS, "tools/call needs the name of a tool");
    };
    let arguments = match &params["arguments"] {
        Value::Null => json!({}),
        arguments => arguments.clone(),
    };
    success_response(id, tools.call(name, arguments))
}

fn success_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Tell Zed whenever the tools offered change, once it confirmed the
/// initialization.
fn watch(output: McpOutput, tools: &ServerTools, initialized: &AtomicBool) {
    let mut seen = ListWatch::default();
    loop {
        if initialized.load(Ordering::Relaxed) && seen.changed(tools) {
            output.send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            }));
        }
        thread::sleep(WATCH_INTERVAL);
    }
}

/// The proxy and the tool names the watcher saw last.
#[derive(Default)]
struct ListWatch {
    endpoint: Option<SideChannelEndpoint>,
    names: Vec<String>,
}

impl ListWatch {
    /// Whether the tool names differ from the last look. The server is only
    /// asked again when its proxy changed or listed nothing yet (it lists
    /// its tools once it has started).
    fn changed(&mut self, tools: &ServerTools) -> bool {
        let endpoint = tools.client().endpoint();
        if endpoint.is_some() && endpoint == self.endpoint && !self.names.is_empty() {
            return false;
        }
        let names = match &endpoint {
            Some(_) => tool_names(tools),
            None => Vec::new(),
        };
        self.endpoint = endpoint;
        if names == self.names {
            return false;
        }
        self.names = names;
        true
    }
}

fn tool_names(tools: &ServerTools) -> Vec<String> {
    let listed = tools.list().unwrap_or_default();
    listed
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::contract::{LIST_AGENT_TOOLS_COMMAND, RUN_AGENT_TOOL_COMMAND};
    use proxy_common::side_channel_client::fake::{result, FakeProxy};
    use proxy_common::test_util::unique_temp_dir;
    use std::sync::atomic::AtomicUsize;

    /// What a test writes to Zed's end of the output.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn messages(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap();
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    fn fake_server() -> FakeProxy {
        FakeProxy::start(|request| match request.params["command"].as_str() {
            Some(LIST_AGENT_TOOLS_COMMAND) => result(json!({ "tools": [
                { "name": "get_file_problems", "inputSchema": { "type": "object" } },
                { "name": "reformat_file", "inputSchema": { "type": "object" } }
            ] })),
            Some(RUN_AGENT_TOOL_COMMAND) => result(json!({
                "content": [{ "type": "text", "text": request.params["arguments"][0]["tool"] }]
            })),
            _ => panic!("unexpected request"),
        })
    }

    /// Zed's messages, one per line, and what the server wrote back.
    fn session(tools: ServerTools, lines: &[Value]) -> (Vec<Value>, bool) {
        let input = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let captured = Captured::default();
        let output = McpOutput::new(Box::new(captured.clone()));
        let initialized = AtomicBool::new(false);
        serve(input.as_bytes(), &output, &Arc::new(tools), &initialized);
        (captured.messages(), initialized.load(Ordering::Relaxed))
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn answers_initialize_ping_and_unknown_methods() {
        let proxy = fake_server();
        let (messages, initialized) = session(
            ServerTools::new(proxy.client(), false),
            &[
                request(1, "initialize", json!({ "protocolVersion": "2025-03-26" })),
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                request(2, "ping", json!({})),
                request(3, "resources/list", json!({})),
            ],
        );
        assert!(initialized);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["id"], 1);
        assert_eq!(messages[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            messages[0]["result"]["capabilities"]["tools"]["listChanged"],
            true
        );
        assert_eq!(
            messages[1],
            json!({ "jsonrpc": "2.0", "id": 2, "result": {} })
        );
        assert_eq!(messages[2]["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn lists_and_calls_the_servers_tools() {
        let proxy = fake_server();
        let (messages, _) = session(
            ServerTools::new(proxy.client(), true),
            &[
                request(1, "tools/list", json!({})),
                request(
                    2,
                    "tools/call",
                    json!({ "name": "reformat_file", "arguments": { "path": "A.java" } }),
                ),
                request(3, "tools/call", json!({ "arguments": {} })),
            ],
        );
        let by_id = |id: u64| messages.iter().find(|message| message["id"] == id).unwrap();
        let listed = by_id(1)["result"]["tools"].as_array().unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(by_id(2)["result"]["content"][0]["text"], "reformat_file");
        assert_eq!(by_id(3)["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn broken_lines_get_a_parse_error() {
        let proxy = fake_server();
        let captured = Captured::default();
        let output = McpOutput::new(Box::new(captured.clone()));
        let input = "{\"jsonrpc\": \"2.0\", \"id\": 1,\n\n";
        serve(
            input.as_bytes(),
            &output,
            &Arc::new(ServerTools::new(proxy.client(), false)),
            &AtomicBool::new(false),
        );
        let messages = captured.messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], Value::Null);
        assert_eq!(messages[0]["error"]["code"], PARSE_ERROR);
    }

    #[test]
    fn without_a_proxy_no_tools_are_listed() {
        let client = SideChannelClient::new(
            &unique_temp_dir("agent-tools-no-proxy"),
            ServerMode::Intellij,
            "/projects/demo",
        );
        let (messages, _) = session(
            ServerTools::new(client, false),
            &[
                request(1, "tools/list", json!({})),
                request(2, "tools/call", json!({ "name": "get_file_problems" })),
            ],
        );
        let by_id = |id: u64| messages.iter().find(|message| message["id"] == id).unwrap();
        assert_eq!(by_id(1)["result"]["tools"], json!([]));
        assert_eq!(by_id(2)["result"]["isError"], true);
    }

    #[test]
    fn the_watch_notices_a_proxy_that_starts_and_restarts() {
        let lists = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lists);
        let first = FakeProxy::start(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            result(json!({ "tools": [{ "name": "get_file_problems" }] }))
        });
        let tools = ServerTools::new(first.client(), false);
        let mut watch = ListWatch::default();
        assert!(watch.changed(&tools));
        assert!(!watch.changed(&tools));
        assert_eq!(lists.load(Ordering::Relaxed), 1, "asked only once");

        FakeProxy::start_in(first.workdir.clone(), |_| {
            result(json!({ "tools": [{ "name": "get_file_problems" }, { "name": "search_text" }] }))
        });
        assert!(watch.changed(&tools));
        assert_eq!(watch.names, ["get_file_problems", "search_text"]);

        std::fs::remove_dir_all(&first.workdir).unwrap();
        assert!(watch.changed(&tools));
        assert!(watch.names.is_empty());
    }
}
