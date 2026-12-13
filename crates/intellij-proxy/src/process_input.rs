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
//!   too; the `<` and one space after it are left out;
//! - in a session attached to a running JVM the debugger does not own the
//!   program's input, so only lines with the `<` prefix are sent.
//!
//! Other lines, and the evaluations behind hovers, the watch list and the
//! variables list, go to the debugger unchanged. Zed's "watch expression"
//! action of the console and "evaluate selected text" use the `repl` context
//! too, so the relay cannot tell them from typed lines. The input request keeps the editor's
//! `seq`, and its answer goes back as the `evaluate` response, with an empty
//! result on success, so the console shows no error; a failure keeps the
//! server's message. Zed writes the typed line into the console itself, so
//! the relay adds no echo. The protocol has no end of input.
//!
//! Whether a thread is stopped follows the adapter's `stopped`, `continued`,
//! `terminated` and `exited` events and the editor's requests that resume
//! the program. A resume counts from the moment the editor sends it: the
//! adapter may report the next stop before it answers the request. Every
//! relayed session starts with a fresh state.

use std::collections::{HashMap, HashSet};

use proxy_common::{contains_subslice, encode_lsp, parse_lsp_content};
use serde_json::{json, Value};

/// The server's DAP request that writes text to the program's `System.in`.
pub const PROCESS_INPUT_COMMAND: &str = "intellij/processInput";

/// Marks a console line as input while a thread is stopped.
const INPUT_PREFIX: char = '<';

/// Requests that make the program run again.
const RESUME_COMMANDS: &[&str] = &[
    "continue",
    "next",
    "stepIn",
    "stepOut",
    "stepBack",
    "reverseContinue",
    "goto",
];

/// The editor requests the routing reads, quoted as they appear in a frame.
const EDITOR_COMMANDS: &[&[u8]] = &[
    b"\"evaluate\"",
    b"\"attach\"",
    b"\"continue\"",
    b"\"next\"",
    b"\"stepIn\"",
    b"\"stepOut\"",
    b"\"stepBack\"",
    b"\"reverseContinue\"",
    b"\"goto\"",
];

/// The events that change whether a thread is stopped, quoted as they
/// appear in a frame.
const STATE_EVENTS: &[&[u8]] = &[
    b"\"stopped\"",
    b"\"continued\"",
    b"\"terminated\"",
    b"\"exited\"",
];

/// The input routing of one debug session.
#[derive(Default)]
pub struct ProcessInput {
    stopped: bool,
    /// The editor attached to a running JVM, whose input the debugger does
    /// not own.
    attached: bool,
    /// `seq` of the console lines sent to the program, not yet answered.
    pending: HashSet<i64>,
    /// `seq` of the resume requests not yet answered, each with whether a
    /// thread was stopped when it was sent.
    resuming: HashMap<i64, bool>,
}

impl ProcessInput {
    /// Editor → adapter: a console line meant for the program becomes
    /// `intellij/processInput`; everything else is returned as it is.
    pub fn route_to_adapter(&mut self, raw: Vec<u8>) -> Vec<u8> {
        if !EDITOR_COMMANDS
            .iter()
            .any(|command| contains_subslice(&raw, command))
        {
            return raw;
        }
        let Some(message) = parse_lsp_content(&raw) else {
            return raw;
        };
        match self.editor_request(&message) {
            Some(input) => encode_lsp(&input).into_bytes(),
            None => raw,
        }
    }

    /// Note a request of the editor. Returns the input request to send in
    /// its place, when it is a console line meant for the program.
    fn editor_request(&mut self, message: &Value) -> Option<Value> {
        if message["type"] != "request" {
            return None;
        }
        let seq = message["seq"].as_i64()?;
        match message["command"].as_str()? {
            "attach" => self.attached = true,
            "evaluate" => {
                let text = self.input_text(&message["arguments"])?;
                self.pending.insert(seq);
                return Some(input_request(seq, &text));
            }
            command if RESUME_COMMANDS.contains(&command) => {
                self.resuming.insert(seq, self.stopped);
                self.stopped = false;
            }
            _ => {}
        }
        None
    }

    /// The text for the program, when the `evaluate` arguments are a console
    /// line meant for it.
    fn input_text(&self, arguments: &Value) -> Option<String> {
        if arguments["context"] != "repl" {
            return None;
        }
        let expression = arguments["expression"].as_str()?;
        if let Some(text) = expression.strip_prefix(INPUT_PREFIX) {
            return Some(line(text.strip_prefix(' ').unwrap_or(text)));
        }
        (!self.stopped && !self.attached).then(|| line(expression))
    }

    /// Adapter → editor: note whether a thread is stopped, and turn the
    /// answer to an input request back into the `evaluate` response the
    /// editor waits for. Other messages are returned as they are.
    pub fn route_to_editor(&mut self, raw: Vec<u8>) -> Vec<u8> {
        if !self.may_concern(&raw) {
            return raw;
        }
        let Some(mut message) = parse_lsp_content(&raw) else {
            return raw;
        };
        if message["type"] == "event" {
            self.track_event(&message);
        } else if message["type"] == "response" && self.answer_input(&mut message) {
            return encode_lsp(&message).into_bytes();
        }
        raw
    }

    /// Whether an adapter frame may change the state or answer a request
    /// this routing waits for; only those are parsed.
    fn may_concern(&self, raw: &[u8]) -> bool {
        let awaited = !self.pending.is_empty() || !self.resuming.is_empty();
        (awaited && contains_subslice(raw, b"\"request_seq\""))
            || (contains_subslice(raw, b"\"event\"")
                && STATE_EVENTS
                    .iter()
                    .any(|event| contains_subslice(raw, event)))
    }

    /// Handle the answer to a request this routing waits for. Returns whether
    /// `message` was an input request's answer and is now the `evaluate`
    /// response. The answer is matched by `request_seq` alone, so an error
    /// that does not name the command is mapped back as well.
    fn answer_input(&mut self, message: &mut Value) -> bool {
        let Some(seq) = message["request_seq"].as_i64() else {
            return false;
        };
        if let Some(was_stopped) = self.resuming.remove(&seq) {
            // A resume the adapter refused leaves the thread where it was.
            if message["success"] != true {
                self.stopped |= was_stopped;
            }
            return false;
        }
        if !self.pending.remove(&seq) {
            return false;
        }
        message["command"] = json!("evaluate");
        if message["success"] == true {
            message["body"] = json!({ "result": "", "variablesReference": 0 });
        }
        true
    }

    fn track_event(&mut self, message: &Value) {
        match message["event"].as_str() {
            Some("stopped") => self.stopped = true,
            // Without `allThreadsContinued` other threads may still be
            // stopped; only an explicit `false` says so for sure.
            Some("continued") if message["body"]["allThreadsContinued"] != false => {
                self.stopped = false;
            }
            Some("terminated" | "exited") => self.stopped = false,
            _ => {}
        }
    }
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

    fn request(seq: i64, command: &str) -> Vec<u8> {
        frame(json!({ "seq": seq, "type": "request", "command": command,
            "arguments": { "threadId": 1 } }))
    }

    fn response(request_seq: i64, command: &str, success: bool) -> Vec<u8> {
        frame(
            json!({ "seq": 91, "type": "response", "request_seq": request_seq,
            "command": command, "success": success }),
        )
    }

    fn is_input(input: &mut ProcessInput, expression: &str) -> bool {
        let raw = evaluate(70, expression, "repl");
        input.route_to_adapter(raw.clone()) != raw
    }

    #[test]
    fn resuming_makes_console_lines_input_again() {
        for resume in [event("continued"), event("terminated"), event("exited")] {
            let mut input = stopped();
            assert_eq!(input.route_to_editor(resume.clone()), resume);
            assert!(is_input(&mut input, "Ada"));
        }
        // The editor's own resume counts from the moment it is sent.
        for command in RESUME_COMMANDS {
            let mut input = stopped();
            let raw = request(2, command);
            assert_eq!(input.route_to_adapter(raw.clone()), raw, "{command}");
            assert!(is_input(&mut input, "Ada"), "{command}");
        }
    }

    #[test]
    fn a_stop_reported_before_the_resume_answer_stays_a_stop() {
        let mut input = stopped();
        input.route_to_adapter(request(2, "next"));
        input.route_to_editor(event("stopped"));
        let answer = response(2, "next", true);
        assert_eq!(input.route_to_editor(answer.clone()), answer);
        assert!(!is_input(&mut input, "name.length()"));
    }

    #[test]
    fn a_refused_resume_leaves_the_thread_stopped() {
        let mut input = stopped();
        input.route_to_adapter(request(2, "continue"));
        input.route_to_editor(response(2, "continue", false));
        assert!(!is_input(&mut input, "x"));
        // Refused while the program ran: it still runs.
        let mut input = ProcessInput::default();
        input.route_to_adapter(request(2, "continue"));
        input.route_to_editor(response(2, "continue", false));
        assert!(is_input(&mut input, "x"));
    }

    #[test]
    fn one_continued_thread_does_not_resume_the_others() {
        let mut input = stopped();
        input.route_to_editor(frame(
            json!({ "seq": 90, "type": "event", "event": "continued",
            "body": { "threadId": 1, "allThreadsContinued": false } }),
        ));
        assert!(!is_input(&mut input, "x"));
        input.route_to_editor(frame(
            json!({ "seq": 91, "type": "event", "event": "continued",
            "body": { "threadId": 1, "allThreadsContinued": true } }),
        ));
        assert!(is_input(&mut input, "x"));
    }

    #[test]
    fn an_attached_session_only_sends_lines_with_the_prefix() {
        let mut input = ProcessInput::default();
        let attach = request(1, "attach");
        assert_eq!(input.route_to_adapter(attach.clone()), attach);
        assert!(!is_input(&mut input, "Ada"));
        assert!(is_input(&mut input, "< Ada"));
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
    fn an_error_that_names_no_command_is_mapped_back_too() {
        let mut input = ProcessInput::default();
        input.route_to_adapter(evaluate(7, "Ada", "repl"));
        let answer = frame(json!({
            "seq": 12, "type": "response", "request_seq": 7,
            "success": false, "message": "Unknown request"
        }));
        let response = sent(&input.route_to_editor(answer.clone()));
        assert_eq!(response["command"], json!("evaluate"));
        assert_eq!(response["message"], json!("Unknown request"));
        // Nothing is awaited anymore: the next answer is not parsed.
        assert!(!input.may_concern(&answer));
    }

    #[test]
    fn other_messages_pass_byte_for_byte() {
        let mut input = stopped();
        // Parsed for the quoted name, but not a state event.
        let output = frame(json!({ "type": "event", "event": "output",
            "body": { "category": "continued", "output": "stopped\n" } }));
        assert!(input.may_concern(&output));
        assert_eq!(input.route_to_editor(output.clone()), output);
        assert!(!is_input(&mut input, "x"));
        // An answer nobody here waits for.
        let answer = response(3, "threads", true);
        assert!(!input.may_concern(&answer));
        assert_eq!(input.route_to_editor(answer.clone()), answer);
        let threads = frame(json!({ "type": "request", "seq": 4, "command": "threads" }));
        assert_eq!(input.route_to_adapter(threads.clone()), threads);
    }
}
