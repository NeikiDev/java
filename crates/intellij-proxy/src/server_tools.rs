//! The IntelliJ server's tools for agents, as MCP tools (see
//! `agent_tools`). The server lists them with `list-mcp-tools` and runs one
//! with `run-mcp-tool`; both go through the proxy's side channel.
//!
//! - Tools are offered as the server reports them: name, description and
//!   input schema. Nothing about them is hardcoded except which ones only
//!   read: the server reports no such mark, so a tool counts as read-only
//!   when the server marks it `readOnlyHint` or its name is in
//!   [`READ_ONLY_TOOLS`]. Unless all tools are allowed, only those are
//!   listed and only those can be called. A tool the list does not know
//!   counts as one that changes something.
//! - A result is passed on as the server sends it (`content`, `isError`,
//!   `structuredContent`). Text beyond [`MAX_RESULT_BYTES`] is cut off with
//!   a note, so one call cannot fill the agent's context.
//! - `jar:` URIs in results stay as they are: they are part of free text
//!   here, not URI fields the proxy could rewrite into library source files.

use serde_json::{json, Map, Value};

use crate::http;
use proxy_common::contract::{ProxyRequest, LIST_AGENT_TOOLS_COMMAND, RUN_AGENT_TOOL_COMMAND};
use proxy_common::side_channel_client::{ClientError, SideChannelClient};

/// Tools of the server that only read, by the names it gives them.
const READ_ONLY_TOOLS: &[&str] = &[
    "analyze_calls",
    "find_files_by_glob",
    "find_files_by_name_keyword",
    "get_all_open_file_paths",
    "get_file_problems",
    "get_file_text_by_path",
    "get_project_dependencies",
    "get_project_modules",
    "get_repositories",
    "get_run_configurations",
    "get_symbol_info",
    "lint_files",
    "list_directory_tree",
    "read_file",
    "search_file",
    "search_in_files_by_regex",
    "search_in_files_by_text",
    "search_regex",
    "search_symbol",
    "search_text",
];

/// Most bytes of text a tool result passes on.
const MAX_RESULT_BYTES: usize = 100 * 1024;

/// What the user sees when no IntelliJ proxy runs for the project.
pub const NOT_RUNNING: &str = "No IntelliJ language server runs for this project. Open a Java \
file of the project with the `intellij` language server enabled (see the extension's README), \
wait until it has started, and try again.";

/// The tools of the IntelliJ server of one project.
pub struct ServerTools {
    client: SideChannelClient,
    all_tools: bool,
}

impl ServerTools {
    /// With `all_tools`, also the tools that change files or run programs.
    pub fn new(client: SideChannelClient, all_tools: bool) -> Self {
        Self { client, all_tools }
    }

    pub fn client(&self) -> &SideChannelClient {
        &self.client
    }

    /// The tools offered, as MCP tools.
    pub fn list(&self) -> Result<Vec<Value>, ClientError> {
        let listed = self.execute(LIST_AGENT_TOOLS_COMMAND, None)?;
        Ok(tool_infos(listed)
            .into_iter()
            .filter(|info| self.all_tools || is_read_only(info))
            .filter_map(to_mcp_tool)
            .collect())
    }

    /// Run tool `name`: the MCP result, an error result when it failed.
    pub fn call(&self, name: &str, arguments: Value) -> Value {
        if let Err(message) = self.check_offered(name) {
            return tool_error(message);
        }
        let call = json!([{ "tool": name, "arguments": arguments }]);
        match self.execute(RUN_AGENT_TOOL_COMMAND, Some(call)) {
            Ok(result) => call_result(result),
            Err(error) => tool_error(failure_message(name, &error)),
        }
    }

    /// Whether `name` is one of the tools offered. Every tool is when all
    /// are allowed: the server itself refuses names it does not know.
    fn check_offered(&self, name: &str) -> Result<(), String> {
        if self.all_tools {
            return Ok(());
        }
        let tools = self.list().map_err(|error| failure_message(name, &error))?;
        if tools.iter().any(|tool| tool["name"] == name) {
            return Ok(());
        }
        Err(format!(
            "`{name}` is not one of the read-only IntelliJ tools offered. Tools that change \
             files or run programs are only offered with `\"read_only\": false` in the \
             settings of the `intellij-tools` context server."
        ))
    }

    fn execute(&self, command: &str, arguments: Option<Value>) -> Result<Value, ClientError> {
        let mut params = json!({ "command": command });
        if let Some(arguments) = arguments {
            params["arguments"] = arguments;
        }
        let request = ProxyRequest {
            method: "workspace/executeCommand".into(),
            params,
        };
        let timeout = http::timeout_for(&request);
        self.client
            .request(&request.method, request.params, timeout)
    }
}

fn failure_message(name: &str, error: &ClientError) -> String {
    match error {
        ClientError::NotRunning => NOT_RUNNING.to_string(),
        ClientError::Foreign => format!(
            "The IntelliJ language server of this project did not answer ({error}). Restart it \
             with `editor: restart language server`."
        ),
        _ => format!("The IntelliJ server could not run `{name}`: {error}"),
    }
}

/// The tool descriptions in a `list-mcp-tools` result: `{ "tools": [...] }`
/// or the list itself.
fn tool_infos(listed: Value) -> Vec<Value> {
    let tools = match listed {
        Value::Object(mut object) => object.remove("tools").unwrap_or_default(),
        other => other,
    };
    match tools {
        Value::Array(tools) => tools,
        _ => Vec::new(),
    }
}

fn is_read_only(info: &Value) -> bool {
    if info["annotations"]["readOnlyHint"] == true {
        return true;
    }
    info["name"]
        .as_str()
        .is_some_and(|name| READ_ONLY_TOOLS.contains(&name))
}

/// The MCP tool for a server's tool description; `None` without a name.
fn to_mcp_tool(info: Value) -> Option<Value> {
    let name = info["name"].as_str()?.to_string();
    let read_only = is_read_only(&info);
    let mut tool = Map::new();
    tool.insert("name".into(), name.into());
    if let Some(description) = info.get("description").filter(|value| value.is_string()) {
        tool.insert("description".into(), description.clone());
    }
    tool.insert("inputSchema".into(), input_schema(&info));
    let mut annotations = info["annotations"].as_object().cloned().unwrap_or_default();
    if read_only {
        annotations.insert("readOnlyHint".into(), true.into());
    }
    if !annotations.is_empty() {
        tool.insert("annotations".into(), annotations.into());
    }
    Some(tool.into())
}

/// The tool's input schema; MCP requires an object schema.
fn input_schema(info: &Value) -> Value {
    match info.get("inputSchema") {
        Some(schema) if schema["type"] == "object" => schema.clone(),
        _ => json!({ "type": "object" }),
    }
}

/// The MCP result of a `run-mcp-tool` result: passed on when it has MCP
/// content, else its JSON as text.
fn call_result(result: Value) -> Value {
    let mut result = if result["content"].is_array() {
        result
    } else {
        json!({ "content": [text_content(json_text(&result))] })
    };
    truncate(&mut result, MAX_RESULT_BYTES);
    result
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

fn text_content(text: String) -> Value {
    json!({ "type": "text", "text": text })
}

fn tool_error(message: String) -> Value {
    json!({ "content": [text_content(message)], "isError": true })
}

/// Cut the text of `result` after `limit` bytes in all and say so. Its
/// `structuredContent` repeats the text, so it goes too.
fn truncate(result: &mut Value, limit: usize) {
    let Some(content) = result["content"].as_array_mut() else {
        return;
    };
    let mut left = limit;
    let mut cut = 0;
    for item in content.iter_mut() {
        let Some(text) = item["text"].as_str() else {
            continue;
        };
        if text.len() <= left {
            left -= text.len();
            continue;
        }
        let kept = floor_char_boundary(text, left);
        cut += text.len() - kept;
        let shortened = text[..kept].to_string();
        item["text"] = shortened.into();
        left = 0;
    }
    if cut == 0 {
        return;
    }
    content.push(text_content(format!(
        "[The IntelliJ tool's result was cut off here: {cut} more bytes. Ask for less, for \
         example a smaller scope or fewer results.]"
    )));
    if let Some(result) = result.as_object_mut() {
        result.remove("structuredContent");
    }
}

/// The largest index up to `index` at which `text` can be split.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::side_channel_client::fake::{result, FakeProxy};
    use proxy_common::test_util::unique_temp_dir;
    use std::sync::{Arc, Mutex};

    fn listed() -> Value {
        json!({ "tools": [
            {
                "name": "get_file_problems",
                "description": "Problems of a file",
                "inputSchema": { "type": "object", "properties": { "filePath": { "type": "string" } } }
            },
            { "name": "rename_refactoring", "description": "Rename a symbol", "inputSchema": { "type": "object" } },
            { "name": "new_tool", "annotations": { "readOnlyHint": true } },
            { "description": "no name" }
        ] })
    }

    /// A proxy that lists [`listed`] and records the tool calls it gets.
    fn server(all_tools: bool, calls: Arc<Mutex<Vec<Value>>>, answer: Value) -> ServerTools {
        let proxy = FakeProxy::start(move |request| {
            assert_eq!(request.method, "workspace/executeCommand");
            match request.params["command"].as_str() {
                Some(LIST_AGENT_TOOLS_COMMAND) => result(listed()),
                Some(RUN_AGENT_TOOL_COMMAND) => {
                    calls
                        .lock()
                        .unwrap()
                        .push(request.params["arguments"].clone());
                    result(answer.clone())
                }
                other => panic!("unexpected command {other:?}"),
            }
        });
        ServerTools::new(proxy.client(), all_tools)
    }

    fn names(tools: &[Value]) -> Vec<&str> {
        tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect()
    }

    #[test]
    fn lists_the_servers_tools_as_mcp_tools() {
        let tools = server(true, Default::default(), Value::Null)
            .list()
            .unwrap();
        assert_eq!(
            names(&tools),
            ["get_file_problems", "rename_refactoring", "new_tool"]
        );
        assert_eq!(tools[0]["description"], "Problems of a file");
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["filePath"]["type"],
            "string"
        );
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        assert!(tools[1].get("annotations").is_none());
        assert_eq!(tools[2]["inputSchema"], json!({ "type": "object" }));
    }

    #[test]
    fn read_only_mode_lists_and_runs_only_read_only_tools() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let tools = server(false, calls.clone(), json!({ "content": [] }));
        assert_eq!(
            names(&tools.list().unwrap()),
            ["get_file_problems", "new_tool"]
        );

        let refused = tools.call("rename_refactoring", json!({ "newName": "x" }));
        assert_eq!(refused["isError"], true);
        assert!(refused["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("\"read_only\": false"));
        assert!(calls.lock().unwrap().is_empty());

        tools.call("get_file_problems", json!({ "filePath": "A.java" }));
        assert_eq!(
            *calls.lock().unwrap(),
            [json!([{ "tool": "get_file_problems", "arguments": { "filePath": "A.java" } }])]
        );
    }

    #[test]
    fn results_are_passed_on() {
        let answer = json!({
            "content": [{ "type": "text", "text": "2 problems" }],
            "isError": false,
            "structuredContent": { "count": 2 }
        });
        let tools = server(true, Default::default(), answer.clone());
        assert_eq!(tools.call("rename_refactoring", json!({})), answer);

        let tools = server(true, Default::default(), json!({ "usages": 3 }));
        assert_eq!(
            tools.call("analyze_calls", json!({}))["content"][0]["text"],
            r#"{"usages":3}"#
        );
    }

    #[test]
    fn without_a_running_proxy_calls_say_how_to_start_one() {
        let client = SideChannelClient::new(
            &unique_temp_dir("no-intellij-proxy"),
            proxy_common::contract::ServerMode::Intellij,
            "/projects/demo",
        );
        let tools = ServerTools::new(client, false);
        assert_eq!(tools.list(), Err(ClientError::NotRunning));
        let answer = tools.call("get_file_problems", json!({}));
        assert_eq!(answer["isError"], true);
        assert_eq!(answer["content"][0]["text"], NOT_RUNNING);
    }

    #[test]
    fn server_errors_become_error_results() {
        let proxy = FakeProxy::start(
            |_| json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32603, "message": "no project" } }),
        );
        let answer = ServerTools::new(proxy.client(), true).call("search_text", json!({}));
        assert_eq!(answer["isError"], true);
        assert_eq!(
            answer["content"][0]["text"],
            "The IntelliJ server could not run `search_text`: the language server answered: no project"
        );
    }

    #[test]
    fn long_results_are_cut_off_with_a_note() {
        let mut result = json!({
            "content": [
                { "type": "text", "text": "abcd" },
                { "type": "image", "data": "..." },
                { "type": "text", "text": "äöü" }
            ],
            "structuredContent": { "text": "abcdäöü" }
        });
        truncate(&mut result, 7);
        assert_eq!(result["content"][0]["text"], "abcd");
        assert_eq!(result["content"][2]["text"], "ä");
        assert!(result["content"][3]["text"]
            .as_str()
            .unwrap()
            .contains("cut off here: 4 more bytes"));
        assert!(result.get("structuredContent").is_none());

        let mut short = json!({ "content": [{ "type": "text", "text": "abc" }] });
        truncate(&mut short, 7);
        assert_eq!(
            short,
            json!({ "content": [{ "type": "text", "text": "abc" }] })
        );
    }

    #[test]
    fn tool_lists_may_also_come_as_an_array() {
        assert_eq!(tool_infos(json!([{ "name": "a" }])).len(), 1);
        assert!(tool_infos(json!({ "toolCount": 0 })).is_empty());
        assert!(tool_infos(Value::Null).is_empty());
    }
}
