//! Typing input into a debugged program.
//!
//! The IntelliJ server starts the program itself and holds its `System.in`.
//! JetBrains' VS Code client sends what the user types there with the custom
//! DAP request `intellij/processInput` (`{ "text": "a line\n" }`), on the same
//! debug connection. Zed has no input for that, but its debug console sends
//! every line as an `evaluate` request with the `repl` context, also while the
//! program runs. The relay turns such a line into `intellij/processInput`:
//!
//! - while no thread is stopped, every console line is input, since the
//!   debugger can only evaluate in a stopped frame;
//! - a line that starts with `<` (as in a shell's input redirection) is input
//!   in any state, so a program stopped at a breakpoint can get its next line
//!   too; the `<` and one space after it are left out.
//!
//! Other lines, and the evaluations behind hovers, watches and the variables
//! list, go to the debugger unchanged. The input request keeps the editor's
//! `seq`, and its answer goes back as the `evaluate` response, with an empty
//! result on success, so the console shows no error; a failure keeps the
//! server's message. Zed writes the typed line into the console itself, so
//! the relay adds no echo. The protocol has no end of input.
//!
//! Whether a thread is stopped follows the adapter's `stopped`, `continued`,
//! `terminated` and `exited` events and its answers to the requests that
//! resume the program. Every relayed session starts with a fresh state.

use std::collections::HashSet;

use proxy_common::{contains_subslice, encode_lsp, parse_lsp_content};
use serde_json::{json, Value};

/// The server's DAP request that writes text to the program's `System.in`.
pub const PROCESS_INPUT_COMMAND: &str = "intellij/processInput";

/// Marks a console line as input while a thread is stopped.
const INPUT_PREFIX: char = '<';

/// Requests whose successful answer means the program runs again.
const RESUME_COMMANDS: &[&str] = &[
    "continue",
    "next",
    "stepIn",
    "stepOut",
    "stepBack",
    "reverseContinue",
    "goto",
];

/// Events that change whether a thread is stopped.
const STATE_EVENTS: &[&str] = &["stopped", "continued", "terminated", "exited"];

/// The input routing of one debug session.
#[derive(Default)]
pub struct ProcessInput {
    stopped: bool,
    /// `seq` of the console lines sent to the program, not yet answered.
    pending: HashSet<i64>,
}

impl ProcessInput {
    /// Editor → adapter: a console line meant for the program becomes
    /// `intellij/processInput`; everything else is returned as it is.
    pub fn route_to_adapter(&mut self, raw: Vec<u8>) -> Vec<u8> {
        if !contains_subslice(&raw, b"\"evaluate\"") || !contains_subslice(&raw, b"\"repl\"") {
            return raw;
        }
        let Some(message) = parse_lsp_content(&raw) else {
            return raw;
        };
        let (Some(text), Some(seq)) = (self.input_text(&message), message["seq"].as_i64()) else {
            return raw;
        };
        self.pending.insert(seq);
        encode_lsp(&input_request(seq, &text)).into_bytes()
    }

    /// The text for the program, when `message` is a console line meant
    /// for it.
    fn input_text(&self, message: &Value) -> Option<String> {
        if message["type"] != "request" || message["command"] != "evaluate" {
            return None;
        }
        let arguments = &message["arguments"];
        if arguments["context"] != "repl" {
            return None;
        }
        let expression = arguments["expression"].as_str()?;
        if let Some(text) = expression.strip_prefix(INPUT_PREFIX) {
            return Some(line(text.strip_prefix(' ').unwrap_or(text)));
        }
        (!self.stopped).then(|| line(expression))
    }

    /// Adapter → editor: note whether a thread is stopped, and turn the
    /// answer to an input request back into the `evaluate` response the
    /// editor waits for. Other messages are returned as they are.
    pub fn route_to_editor(&mut self, raw: Vec<u8>) -> Vec<u8> {
        if !may_concern(&raw) {
            return raw;
        }
        let Some(mut message) = parse_lsp_content(&raw) else {
            return raw;
        };
        if self.answer_input(&mut message) {
            return encode_lsp(&message).into_bytes();
        }
        self.track(&message);
        raw
    }

    fn answer_input(&mut self, message: &mut Value) -> bool {
        if message["type"] != "response" || message["command"] != PROCESS_INPUT_COMMAND {
            return false;
        }
        let Some(seq) = message["request_seq"].as_i64() else {
            return false;
        };
        if !self.pending.remove(&seq) {
            return false;
        }
        message["command"] = json!("evaluate");
        if message["success"] == true {
            message["body"] = json!({ "result": "", "variablesReference": 0 });
        }
        true
    }

    fn track(&mut self, message: &Value) {
        match message["type"].as_str() {
            Some("event") => self.track_event(message["event"].as_str()),
            Some("response") => self.track_response(message),
            _ => {}
        }
    }

    fn track_event(&mut self, event: Option<&str>) {
        match event {
            Some("stopped") => self.stopped = true,
            Some("continued" | "terminated" | "exited") => self.stopped = false,
            _ => {}
        }
    }

    fn track_response(&mut self, message: &Value) {
        let resumed = message["success"] == true
            && message["command"]
                .as_str()
                .is_some_and(|command| RESUME_COMMANDS.contains(&command));
        if resumed {
            self.stopped = false;
        }
    }
}

/// Whether an adapter frame may change the state or answer an input
/// request; only those are parsed.
fn may_concern(raw: &[u8]) -> bool {
    let quoted = |name: &str| contains_subslice(raw, format!("\"{name}\"").as_bytes());
    quoted(PROCESS_INPUT_COMMAND)
        || STATE_EVENTS.iter().any(|event| quoted(event))
        || RESUME_COMMANDS.iter().any(|command| quoted(command))
}

fn input_request(seq: i64, text: &str) -> Value {
    json!({
        "seq": seq,
        "type": "request",
        "command": PROCESS_INPUT_COMMAND,
        "arguments": { "text": text },
    })
}

fn line(text: &str) -> String {
    format!("{text}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: Value) -> Vec<u8> {
        encode_lsp(&value).into_bytes()
    }

    fn evaluate(seq: i64, expression: &str, context: &str) -> Vec<u8> {
        frame(json!({
            "seq": seq, "type": "request", "command": "evaluate",
            "arguments": { "expression": expression, "context": context }
        }))
    }

    fn event(name: &str) -> Vec<u8> {
        frame(json!({ "seq": 90, "type": "event", "event": name, "body": { "threadId": 1 } }))
    }

    fn stopped() -> ProcessInput {
        let mut input = ProcessInput::default();
        input.route_to_editor(event("stopped"));
        input
    }

    fn sent(raw: &[u8]) -> Value {
        parse_lsp_content(raw).unwrap()
    }

    #[test]
    fn a_console_line_while_running_goes_to_the_program() {
        let mut input = ProcessInput::default();
        let request = sent(&input.route_to_adapter(evaluate(7, "Ada", "repl")));
        assert_eq!(
            request,
            json!({
                "seq": 7, "type": "request", "command": "intellij/processInput",
                "arguments": { "text": "Ada\n" }
            })
        );
        // An empty line is an Enter for the program.
        let request = sent(&input.route_to_adapter(evaluate(8, "", "repl")));
        assert_eq!(request["arguments"]["text"], json!("\n"));
    }

    #[test]
    fn a_console_line_while_stopped_is_evaluated() {
        let mut input = stopped();
        let raw = evaluate(7, "name.length()", "repl");
        assert_eq!(input.route_to_adapter(raw.clone()), raw);
    }

    #[test]
    fn the_prefix_sends_input_while_stopped() {
        let mut input = stopped();
        let request = sent(&input.route_to_adapter(evaluate(7, "< Ada Lovelace", "repl")));
        assert_eq!(request["command"], json!(PROCESS_INPUT_COMMAND));
        assert_eq!(request["arguments"]["text"], json!("Ada Lovelace\n"));
        let request = sent(&input.route_to_adapter(evaluate(8, "<42", "repl")));
        assert_eq!(request["arguments"]["text"], json!("42\n"));
        // Running: the prefix is left out as well.
        let mut input = ProcessInput::default();
        let request = sent(&input.route_to_adapter(evaluate(9, "<  two spaces", "repl")));
        assert_eq!(request["arguments"]["text"], json!(" two spaces\n"));
    }

    #[test]
    fn hovers_watches_and_variables_are_never_input() {
        let mut input = ProcessInput::default();
        for context in ["hover", "watch", "variables", "clipboard"] {
            let raw = evaluate(7, "< name", context);
            assert_eq!(input.route_to_adapter(raw.clone()), raw, "{context}");
        }
        let raw = frame(json!({
            "seq": 7, "type": "request", "command": "evaluate",
            "arguments": { "expression": "name" }
        }));
        assert_eq!(input.route_to_adapter(raw.clone()), raw);
    }

    #[test]
    fn resuming_makes_console_lines_input_again() {
        for resume in [
            event("continued"),
            event("terminated"),
            frame(json!({ "seq": 3, "type": "response", "request_seq": 2,
                "command": "next", "success": true })),
        ] {
            let mut input = stopped();
            assert_eq!(input.route_to_editor(resume.clone()), resume);
            let request = sent(&input.route_to_adapter(evaluate(7, "Ada", "repl")));
            assert_eq!(request["command"], json!(PROCESS_INPUT_COMMAND));
        }
        // A step the adapter refused leaves the thread stopped.
        let mut input = stopped();
        input.route_to_editor(frame(
            json!({ "seq": 3, "type": "response", "request_seq": 2,
            "command": "continue", "success": false }),
        ));
        let raw = evaluate(7, "x", "repl");
        assert_eq!(input.route_to_adapter(raw.clone()), raw);
    }

    #[test]
    fn the_answer_becomes_an_empty_evaluate_result() {
        let mut input = ProcessInput::default();
        input.route_to_adapter(evaluate(7, "Ada", "repl"));
        let answer = frame(json!({
            "seq": 12, "type": "response", "request_seq": 7,
            "command": "intellij/processInput", "success": true
        }));
        assert_eq!(
            sent(&input.route_to_editor(answer.clone())),
            json!({
                "seq": 12, "type": "response", "request_seq": 7, "command": "evaluate",
                "success": true, "body": { "result": "", "variablesReference": 0 }
            })
        );
        // Answered once: the same answer again is not the editor's.
        assert_eq!(input.route_to_editor(answer.clone()), answer);
    }

    #[test]
    fn a_failure_keeps_the_servers_message() {
        let mut input = ProcessInput::default();
        input.route_to_adapter(evaluate(7, "Ada", "repl"));
        let answer = frame(json!({
            "seq": 12, "type": "response", "request_seq": 7,
            "command": "intellij/processInput", "success": false,
            "message": "The process has no input"
        }));
        let response = sent(&input.route_to_editor(answer));
        assert_eq!(response["command"], json!("evaluate"));
        assert_eq!(response["success"], json!(false));
        assert_eq!(response["message"], json!("The process has no input"));
        assert_eq!(response.get("body"), None);
    }

    #[test]
    fn other_messages_pass_byte_for_byte() {
        let mut input = ProcessInput::default();
        let output = frame(json!({ "type": "event", "event": "output",
            "body": { "output": "stopped\n" } }));
        assert_eq!(input.route_to_editor(output.clone()), output);
        let threads = frame(json!({ "type": "request", "seq": 4, "command": "threads" }));
        assert_eq!(input.route_to_adapter(threads.clone()), threads);
    }
}
