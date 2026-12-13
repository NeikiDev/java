//! Refactorings that ask the user something on the way: pick one of several
//! actions (which class to import), fill in options (Extract method, Change
//! signature) or confirm the conflicts a change would cause (Rename).
//!
//! The server asks with messages of its own, and only an editor that
//! announces them in the experimental client capabilities of `initialize`
//! gets them:
//!
//! - `intellij/chooseAction` (`actionChooser`), a notification: a title and
//!   entries, each with a name and a command. The editor runs the command
//!   of the chosen entry (`workspace/executeCommand`); nothing when the
//!   user chooses none.
//! - `intellij/showConflicts` (`conflictView`), a request: a title, the
//!   conflicts (messages and where they are) and the labels of the two
//!   buttons. The answer is `{ "decision": "continue" }` or `"cancel"`.
//! - `intellij/editOptions` (`editOptions`), a request: a form with its
//!   controls and their values. The answer is `{ "values": {...} }`, or
//!   `{}` to cancel. See [`crate::edit_options`].
//!
//! JetBrains' extension also sets `lazyIntentions` in the initialization
//! options. The server then offers a code action without carrying it out,
//! and carries it out when the editor runs the action's command. Only then
//! can an action ask the user something. The Zed extension sets it with
//! the other initialization options, so a reload of the workspace sends
//! it again.
//!
//! Zed has no picker or form an extension could open, so the proxy asks
//! with `window/showMessageRequest`, which Zed shows as a notification with
//! one button per action, and answers the server once the user clicked
//! one. Closing the notification answers nothing, which counts as a cancel,
//! and so does no answer within ten minutes. Each question waits on its
//! own thread: the user may take minutes.
//!
//! The text of a question is the server's, and it quotes names from the
//! project. Zed renders it as Markdown, so the proxy escapes it and limits
//! its length and the number of buttons ([`Prompt::new`]).
//!
//! The setting `interactive_refactorings` (`false`) turns all of this off;
//! the server then gets the capabilities of Zed alone, as before.

use std::{collections::HashSet, io::Write, sync::Arc, thread, time::Duration};

use proxy_common::{contains_subslice, file_uri_to_path, send_lsp};
use serde_json::{json, Map, Value};

use crate::{
    edit_options, lsp_warn,
    message_text::{inline, one_line},
    output::Output,
    pending::PendingResponses,
};
use proxy_common::side_channel::LspChannel;

const CHOOSE_ACTION: &str = "intellij/chooseAction";
const SHOW_CONFLICTS: &str = "intellij/showConflicts";
const EDIT_OPTIONS: &str = "intellij/editOptions";
const MESSAGES: [&str; 3] = [CHOOSE_ACTION, SHOW_CONFLICTS, EDIT_OPTIONS];
/// The experimental client capabilities that let the server send them.
const CAPABILITIES: [&str; 3] = ["actionChooser", "conflictView", "editOptions"];
/// LSP `MessageType`s.
pub const WARNING: u8 = 2;
pub const INFO: u8 = 3;
/// How long the server may take to carry out a chosen action. It may ask
/// for options on the way, so this leaves the user time to answer.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a question waits for its answer. Afterwards it counts as
/// closed, so the server's request does not stay open for good.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// LSP `InternalError`.
const INTERNAL_ERROR: i64 = -32603;
/// The most buttons of one question, and the most characters of a button.
const MAX_BUTTONS: usize = 12;
const MAX_BUTTON_CHARS: usize = 60;
/// The most characters of one text of the server (a title, a label, a
/// value, a conflict) in a question, and the most conflicts listed.
pub const MAX_TEXT_CHARS: usize = 200;
const MAX_CONFLICTS: usize = 20;

/// A question for the user: a message and the titles of its buttons.
#[derive(Debug, PartialEq)]
pub struct Prompt {
    pub level: u8,
    /// Markdown, as Zed renders it.
    pub message: String,
    pub actions: Vec<String>,
}

impl Prompt {
    /// A question with one button per title, in their order. A title is
    /// cut to one short line, and a repeated one gets a number, so every
    /// button says which title it stands for ([`Prompt::index_of`]). Past
    /// [`MAX_BUTTONS`] the rest is left out, which the message then says.
    pub fn new<'a>(
        level: u8,
        mut message: String,
        titles: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let titles: Vec<&str> = titles.into_iter().collect();
        let left_out = titles.len().saturating_sub(MAX_BUTTONS);
        if left_out > 0 {
            message.push_str(&format!("\n\n{left_out} more choices are not shown."));
        }
        let mut actions: Vec<String> = Vec::new();
        let mut taken = HashSet::new();
        for title in titles.into_iter().take(MAX_BUTTONS) {
            let action = unused_title(&one_line(title, MAX_BUTTON_CHARS), &taken);
            taken.insert(action.clone());
            actions.push(action);
        }
        Self {
            level,
            message,
            actions,
        }
    }

    /// Which of the titles the button titled `answer` stands for.
    pub fn index_of(&self, answer: &str) -> Option<usize> {
        self.actions.iter().position(|action| action == answer)
    }

    /// The `window/showMessageRequest` request with `id` that asks it.
    fn request(&self, id: &Value) -> Value {
        let actions: Vec<Value> = self
            .actions
            .iter()
            .map(|title| json!({ "title": title }))
            .collect();
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "window/showMessageRequest",
            "params": { "type": self.level, "message": self.message, "actions": actions }
        })
    }
}

/// `title`, or `title (2)`, `title (3)` and so on when it is `taken`.
fn unused_title(title: &str, taken: &HashSet<String>) -> String {
    let mut candidate = title.to_string();
    let mut number = 1;
    while taken.contains(&candidate) {
        number += 1;
        candidate = format!("{title} ({number})");
    }
    candidate
}

/// Carries the server's questions to the editor and the answers back.
pub struct RefactoringDialogs<W> {
    channel: LspChannel<W>,
    output: Output,
    /// The editor's answers to the proxy's questions.
    answers: Arc<PendingResponses>,
}

impl<W> Clone for RefactoringDialogs<W> {
    fn clone(&self) -> Self {
        Self {
            channel: self.channel.clone(),
            output: self.output.clone(),
            answers: Arc::clone(&self.answers),
        }
    }
}

impl<W: Write + Send + 'static> RefactoringDialogs<W> {
    pub fn new(channel: LspChannel<W>, output: Output) -> Self {
        Self {
            channel,
            output,
            answers: Arc::new(PendingResponses::new()),
        }
    }

    /// Server → editor: take one of the server's questions and ask it on a
    /// thread of its own. Returns whether `message` was one.
    pub fn handle(&self, message: Value) -> bool {
        let is_question = message["method"]
            .as_str()
            .is_some_and(|method| MESSAGES.contains(&method));
        if !is_question {
            return false;
        }
        let id = message.get("id").cloned();
        let dialogs = self.clone();
        let spawned = thread::Builder::new()
            .name("refactoring-dialog".into())
            .spawn(move || dialogs.ask_server_question(&message));
        if let Err(error) = spawned {
            lsp_warn!("[refactoring] cannot start a dialog: {error}");
            self.refuse(id);
        }
        true
    }

    /// Answer the server's request `id` with an error, so it does not wait
    /// for a question that was never asked.
    fn refuse(&self, id: Option<Value>) {
        let Some(id) = id else {
            return;
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": INTERNAL_ERROR, "message": "The question could not be asked" }
        });
        send_lsp(&self.channel.writer, &response);
    }

    /// Editor → proxy: the editor's answer to one of the proxy's questions.
    pub fn answered(&self, message: Value) {
        self.answers.route(message);
    }

    fn ask_server_question(&self, message: &Value) {
        let params = &message["params"];
        let ask = |prompt: &Prompt| self.ask(prompt);
        match message["method"].as_str() {
            Some(CHOOSE_ACTION) => {
                if let Some(command) = choose_action(params, ask) {
                    self.run(command);
                }
            }
            Some(SHOW_CONFLICTS) => self.respond(message, show_conflicts(params, ask)),
            Some(EDIT_OPTIONS) => self.respond(message, edit_options::edit(params, ask)),
            _ => {}
        }
    }

    /// Ask the user and wait for the title of the button they clicked;
    /// `None` when they closed the question or did not answer in time.
    fn ask(&self, prompt: &Prompt) -> Option<String> {
        let id = self.channel.next_id("prompt");
        let answer = self.answers.register(id.clone());
        if !self.output.send_value(&prompt.request(&id)) {
            self.answers.remove(&id);
            return None;
        }
        let Ok(response) = answer.recv_timeout(ANSWER_TIMEOUT) else {
            self.answers.remove(&id);
            return None;
        };
        response
            .pointer("/result/title")?
            .as_str()
            .map(str::to_string)
    }

    fn respond(&self, request: &Value, result: Value) {
        let Some(id) = request.get("id") else {
            return;
        };
        let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        send_lsp(&self.channel.writer, &response);
    }

    /// Have the server carry out the chosen action.
    fn run(&self, command: Value) {
        let response =
            self.channel
                .send_request("workspace/executeCommand".into(), command, COMMAND_TIMEOUT);
        if let Some(error) = response.get("error") {
            lsp_warn!("[refactoring] the chosen action failed: {error}");
        }
    }
}

/// Whether a raw server message may be one of its questions.
pub fn may_concern(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"intellij/")
        && MESSAGES
            .iter()
            .any(|method| contains_subslice(raw, method.as_bytes()))
}

/// Whether a raw editor message may be the `initialize` request.
pub fn may_be_initialize(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"initialize\"")
}

/// Editor → server: announce the questions the proxy can ask in the
/// `initialize` request. Returns whether `message` changed.
pub fn announce(message: &mut Value) -> bool {
    if message["method"] != "initialize" {
        return false;
    }
    let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) else {
        return false;
    };
    let experimental =
        object_at(params, "capabilities").and_then(|caps| object_at(caps, "experimental"));
    if let Some(experimental) = experimental {
        for capability in CAPABILITIES {
            experimental.insert(capability.into(), json!(true));
        }
    }
    true
}

/// The object under `key`, created when it is missing or `null`; `None`
/// when it is something else.
fn object_at<'a>(map: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Map<String, Value>> {
    let value = map.entry(key).or_insert(Value::Null);
    if value.is_null() {
        *value = json!({});
    }
    value.as_object_mut()
}

/// Ask which entry of an `intellij/chooseAction` to run; the
/// `workspace/executeCommand` parameters of the chosen one.
fn choose_action(params: &Value, mut ask: impl FnMut(&Prompt) -> Option<String>) -> Option<Value> {
    let entries: Vec<(&str, &Value)> = params["entries"]
        .as_array()?
        .iter()
        .filter_map(|entry| Some((entry["name"].as_str()?, &entry["command"])))
        .collect();
    if entries.is_empty() {
        return None;
    }
    let prompt = Prompt::new(
        INFO,
        bold(text_or(params, "title", "Choose an action")),
        entries.iter().map(|(name, _)| *name),
    );
    let chosen = prompt.index_of(&ask(&prompt)?)?;
    let (_, command) = entries.get(chosen)?;
    Some(json!({
        "command": command["command"],
        "arguments": command.get("arguments").cloned().unwrap_or_else(|| json!([])),
    }))
}

/// Ask whether to go on despite the conflicts of an
/// `intellij/showConflicts`; the decision for the server.
fn show_conflicts(params: &Value, mut ask: impl FnMut(&Prompt) -> Option<String>) -> Value {
    let proceed = text_or(params, "continueLabel", "Continue");
    let cancel = text_or(params, "cancelLabel", "Cancel");
    let prompt = Prompt::new(WARNING, conflicts_message(params), [proceed, cancel]);
    let answer = ask(&prompt).and_then(|title| prompt.index_of(&title));
    let decision = if answer == Some(0) {
        "continue"
    } else {
        "cancel"
    };
    json!({ "decision": decision })
}

/// The title, then one line per conflict, up to [`MAX_CONFLICTS`].
fn conflicts_message(params: &Value) -> String {
    let mut lines = vec![bold(text_or(params, "title", "Conflicts")), String::new()];
    let conflicts = params["conflicts"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    lines.extend(conflicts.iter().take(MAX_CONFLICTS).map(conflict_line));
    let left_out = conflicts.len().saturating_sub(MAX_CONFLICTS);
    if left_out > 0 {
        lines.push(format!("- and {left_out} more"));
    }
    lines.join("\n")
}

/// `- File.java:12: message`, or `- message` for a conflict without a
/// place (in a library).
fn conflict_line(conflict: &Value) -> String {
    let message = conflict["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let message = inline(&message, MAX_TEXT_CHARS);
    match conflict_place(&conflict["location"]) {
        Some(place) => format!("- {place}: {message}"),
        None => format!("- {message}"),
    }
}

/// The file name and line (counted from 1) of a conflict's location.
fn conflict_place(location: &Value) -> Option<String> {
    let path = file_uri_to_path(location["uri"].as_str()?)?;
    let name = inline(path.file_name()?.to_str()?, MAX_TEXT_CHARS);
    let line = location.pointer("/range/start/line")?.as_u64()?;
    Some(format!("{name}:{}", line.saturating_add(1)))
}

/// The non-empty string under `key` of `params`, or `fallback`.
pub fn text_or<'a>(params: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    params[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(fallback)
}

/// `text` of the server as one bold line of Markdown.
pub fn bold(text: &str) -> String {
    format!("**{}**", inline(text, MAX_TEXT_CHARS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tcp::connected_streams;
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};
    use std::{
        net::TcpStream,
        sync::{atomic::AtomicU64, Mutex},
    };

    /// Answers a prompt with the button titled `title`.
    fn click(title: &str) -> impl FnMut(&Prompt) -> Option<String> + '_ {
        move |prompt| {
            assert!(prompt.actions.iter().any(|action| action == title));
            Some(title.to_string())
        }
    }

    fn import_choice() -> Value {
        json!({
            "title": "Choose class to import",
            "entries": [
                { "name": "java.util.List", "command": { "title": "", "command": "intellij.run", "arguments": [1] } },
                { "name": "java.awt.List", "command": { "title": "", "command": "intellij.run", "arguments": [2] } }
            ]
        })
    }

    #[test]
    fn each_entry_is_a_button_and_the_chosen_one_runs() {
        let mut asked = None;
        let command = choose_action(&import_choice(), |prompt| {
            asked = Some(prompt.actions.clone());
            Some("java.awt.List".to_string())
        });
        assert_eq!(
            asked.unwrap(),
            ["java.util.List", "java.awt.List"],
            "in the server's order"
        );
        assert_eq!(
            command,
            Some(json!({ "command": "intellij.run", "arguments": [2] }))
        );
    }

    #[test]
    fn nothing_runs_when_no_action_is_chosen() {
        assert_eq!(choose_action(&import_choice(), |_| None), None);
        let without_entries = json!({ "title": "Choose", "entries": [] });
        assert_eq!(
            choose_action(&without_entries, |_| panic!("nothing to ask")),
            None
        );
    }

    fn rename_conflicts() -> Value {
        json!({
            "title": "Problems detected",
            "conflicts": [
                {
                    "messages": ["Method total() is already defined", "in class Cart"],
                    "location": {
                        "uri": "file:///p/src/shop/Cart.java",
                        "range": { "start": { "line": 11, "character": 4 }, "end": { "line": 11, "character": 9 } }
                    }
                },
                { "messages": ["A library class\n  uses it"], "location": null }
            ],
            "continueLabel": "Continue",
            "cancelLabel": "Cancel",
            "revealLabel": "Show",
            "documentChangedLabel": "Changed"
        })
    }

    #[test]
    fn conflicts_are_listed_with_their_places() {
        let mut message = String::new();
        let decision = show_conflicts(&rename_conflicts(), |prompt| {
            assert_eq!(prompt.level, WARNING);
            assert_eq!(prompt.actions, ["Continue", "Cancel"]);
            message = prompt.message.clone();
            Some("Continue".to_string())
        });
        assert_eq!(decision, json!({ "decision": "continue" }));
        assert_eq!(
            message,
            "**Problems detected**\n\n\
             - Cart.java:12: Method total() is already defined in class Cart\n\
             - A library class uses it"
        );
    }

    #[test]
    fn conflicts_are_cancelled_unless_the_user_continues() {
        let conflicts = rename_conflicts();
        assert_eq!(
            show_conflicts(&conflicts, click("Cancel")),
            json!({ "decision": "cancel" })
        );
        assert_eq!(
            show_conflicts(&conflicts, |_| None),
            json!({ "decision": "cancel" }),
            "the notification was closed"
        );
    }

    #[test]
    fn the_initialize_request_announces_the_questions() {
        let mut initialize = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "capabilities": { "experimental": { "serverStatusNotification": true } },
            "initializationOptions": { "importInspectionProfile": true }
        } });
        assert!(announce(&mut initialize));
        let params = &initialize["params"];
        assert_eq!(
            params["capabilities"]["experimental"],
            json!({
                "serverStatusNotification": true,
                "actionChooser": true,
                "conflictView": true,
                "editOptions": true
            })
        );
        // The options are the extension's: a reload sends the same ones.
        assert_eq!(
            params["initializationOptions"],
            json!({ "importInspectionProfile": true })
        );
    }

    #[test]
    fn buttons_are_short_unique_and_limited() {
        let long = "x".repeat(2 * MAX_BUTTON_CHARS);
        let prompt = Prompt::new(
            INFO,
            "Pick".into(),
            ["List", "List", "List (2)", "a\nb", long.as_str()],
        );
        assert_eq!(
            prompt.actions[..4],
            ["List", "List (2)", "List (2) (2)", "a b"]
        );
        assert_eq!(prompt.actions[4].chars().count(), MAX_BUTTON_CHARS + 1);
        assert_eq!(prompt.index_of("List (2)"), Some(1));
        assert_eq!(prompt.index_of("other"), None);
        assert_eq!(prompt.message, "Pick");

        let many: Vec<String> = (0..MAX_BUTTONS + 3)
            .map(|n| format!("choice {n}"))
            .collect();
        let prompt = Prompt::new(INFO, "Pick".into(), many.iter().map(String::as_str));
        assert_eq!(prompt.actions.len(), MAX_BUTTONS);
        assert_eq!(prompt.message, "Pick\n\n3 more choices are not shown.");
    }

    #[test]
    fn entries_with_the_same_name_run_their_own_command() {
        let params = json!({ "title": "Import", "entries": [
            { "name": "List", "command": { "command": "first" } },
            { "command": { "command": "nameless" } },
            { "name": "List", "command": { "command": "second", "arguments": [1] } }
        ] });
        let chosen = choose_action(&params, |prompt| {
            assert_eq!(prompt.actions, ["List", "List (2)"]);
            Some("List (2)".into())
        });
        assert_eq!(
            chosen,
            Some(json!({ "command": "second", "arguments": [1] }))
        );
    }

    #[test]
    fn the_servers_text_cannot_format_a_question() {
        let conflicts: Vec<Value> = (0..MAX_CONFLICTS + 2)
            .map(|n| json!({ "messages": [format!("Conflict <b>{n}</b>\nwith [a](http://b)")] }))
            .collect();
        let params = json!({ "title": "**Rename** `x`", "conflicts": conflicts });
        let message = conflicts_message(&params);
        let lines: Vec<&str> = message.lines().collect();
        assert_eq!(lines[0], "**\\*\\*Rename\\*\\* \\`x\\`**");
        assert_eq!(
            lines[2],
            "- Conflict \\<b\\>0\\</b\\> with \\[a\\](http://b)"
        );
        assert_eq!(lines.len(), 2 + MAX_CONFLICTS + 1);
        assert_eq!(lines.last(), Some(&"- and 2 more"));
    }

    #[test]
    fn equal_labels_still_tell_continue_from_cancel() {
        let params = json!({ "continueLabel": "OK", "cancelLabel": "OK" });
        let decide = |title: &str| {
            show_conflicts(&params, |prompt| {
                assert_eq!(prompt.actions, ["OK", "OK (2)"]);
                Some(title.to_string())
            })
        };
        assert_eq!(decide("OK"), json!({ "decision": "continue" }));
        assert_eq!(decide("OK (2)"), json!({ "decision": "cancel" }));
    }

    #[test]
    fn only_the_initialize_request_is_changed() {
        let mut without_capabilities = json!({ "id": 0, "method": "initialize", "params": {
            "capabilities": null, "initializationOptions": null
        } });
        assert!(announce(&mut without_capabilities));
        assert_eq!(
            without_capabilities["params"],
            json!({
                "capabilities": { "experimental": {
                    "actionChooser": true, "conflictView": true, "editOptions": true
                } },
                "initializationOptions": null
            })
        );

        let mut other = json!({ "id": 1, "method": "shutdown" });
        assert!(!announce(&mut other));
    }

    /// Dialogs whose server and editor are the test itself.
    struct Session {
        dialogs: RefactoringDialogs<TcpStream>,
        server: LspReader<TcpStream>,
        editor: LspReader<TcpStream>,
        pending: Arc<PendingResponses>,
        output: Output,
    }

    impl Session {
        fn start() -> Self {
            let (to_server, server) = connected_streams();
            let (to_editor, editor) = connected_streams();
            let pending = Arc::new(PendingResponses::new());
            let channel = LspChannel {
                writer: Arc::new(Mutex::new(to_server)),
                pending: Arc::clone(&pending),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "test-proxy-".into(),
            };
            let output = Output::start_with_writer(to_editor);
            Self {
                dialogs: RefactoringDialogs::new(channel, output.clone()),
                server: LspReader::new(server),
                editor: LspReader::new(editor),
                pending,
                output,
            }
        }

        fn editor_receives(&mut self) -> Value {
            parse_lsp_content(&self.editor.read_message().unwrap().unwrap()).unwrap()
        }

        fn server_receives(&mut self) -> Value {
            parse_lsp_content(&self.server.read_message().unwrap().unwrap()).unwrap()
        }

        /// The editor clicks the button titled `title` of `prompt`.
        fn editor_clicks(&self, prompt: &Value, title: &str) {
            let answer =
                json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": { "title": title } });
            self.dialogs.answered(answer);
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.output.shutdown();
        }
    }

    #[test]
    fn a_chosen_import_is_run_by_the_server() {
        let mut session = Session::start();
        let notification =
            json!({ "jsonrpc": "2.0", "method": CHOOSE_ACTION, "params": import_choice() });
        assert!(session.dialogs.handle(notification));

        let prompt = session.editor_receives();
        assert_eq!(prompt["method"], json!("window/showMessageRequest"));
        assert_eq!(
            prompt["params"]["actions"],
            json!([{ "title": "java.util.List" }, { "title": "java.awt.List" }])
        );
        session.editor_clicks(&prompt, "java.util.List");

        let execute = session.server_receives();
        assert_eq!(execute["method"], json!("workspace/executeCommand"));
        assert_eq!(
            execute["params"],
            json!({ "command": "intellij.run", "arguments": [1] })
        );
        let done = json!({ "jsonrpc": "2.0", "id": execute["id"], "result": null });
        assert!(session.pending.route(done).is_none());
    }

    #[test]
    fn the_server_gets_the_answer_to_its_request() {
        let mut session = Session::start();
        let request = json!({
            "jsonrpc": "2.0", "id": 41, "method": SHOW_CONFLICTS, "params": rename_conflicts()
        });
        assert!(session.dialogs.handle(request));

        let prompt = session.editor_receives();
        session.editor_clicks(&prompt, "Continue");
        assert_eq!(
            session.server_receives(),
            json!({ "jsonrpc": "2.0", "id": 41, "result": { "decision": "continue" } })
        );
    }

    #[test]
    fn other_server_messages_are_left_alone() {
        let session = Session::start();
        let diagnostics =
            json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {} });
        assert!(!session.dialogs.handle(diagnostics));
        assert!(may_concern(
            encode_lsp(&json!({ "method": EDIT_OPTIONS })).as_bytes()
        ));
        assert!(!may_concern(b"{\"method\":\"window/logMessage\"}"));
    }
}
