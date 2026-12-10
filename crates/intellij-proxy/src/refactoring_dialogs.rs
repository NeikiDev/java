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
//! can an action ask the user something. The proxy sets it too, unless the
//! user's `initialization_options` set it already.
//!
//! Zed has no picker or form an extension could open, so the proxy asks
//! with `window/showMessageRequest`, which Zed shows as a notification with
//! one button per action, and answers the server once the user clicked
//! one. Closing the notification answers nothing, which counts as a cancel.
//! Each question waits on its own thread: the user may take minutes.
//!
//! The setting `interactive_refactorings` (`false`) turns all of this off;
//! the server then gets the capabilities of Zed alone, as before.

use std::{io::Write, sync::Arc, thread, time::Duration};

use proxy_common::{contains_subslice, file_uri_to_path, send_lsp};
use serde_json::{json, Map, Value};

use crate::{edit_options, lsp_warn, output::Output, pending::PendingResponses};
use proxy_common::side_channel::LspChannel;

const CHOOSE_ACTION: &str = "intellij/chooseAction";
const SHOW_CONFLICTS: &str = "intellij/showConflicts";
const EDIT_OPTIONS: &str = "intellij/editOptions";
const MESSAGES: [&str; 3] = [CHOOSE_ACTION, SHOW_CONFLICTS, EDIT_OPTIONS];
/// The experimental client capabilities that let the server send them.
const CAPABILITIES: [&str; 3] = ["actionChooser", "conflictView", "editOptions"];
const LAZY_INTENTIONS: &str = "lazyIntentions";
/// LSP `MessageType`s.
pub const WARNING: u8 = 2;
pub const INFO: u8 = 3;
/// How long the server may take to carry out a chosen action. It may ask
/// for options on the way, so this leaves the user time to answer.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A question for the user: a message and the titles of its buttons.
#[derive(Debug, PartialEq)]
pub struct Prompt {
    pub level: u8,
    /// Markdown, as Zed renders it.
    pub message: String,
    pub actions: Vec<String>,
}

impl Prompt {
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
        let dialogs = self.clone();
        let spawned = thread::Builder::new()
            .name("refactoring-dialog".into())
            .spawn(move || dialogs.ask_server_question(&message));
        if let Err(error) = spawned {
            lsp_warn!("[refactoring] cannot start a dialog: {error}");
        }
        true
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
    /// `None` when they closed the question.
    fn ask(&self, prompt: &Prompt) -> Option<String> {
        let id = self.channel.next_id("prompt");
        let answer = self.answers.register(id.clone());
        if !self.output.send_value(&prompt.request(&id)) {
            self.answers.remove(&id);
            return None;
        }
        let response = answer.recv().ok()?;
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
/// `initialize` request, and ask for lazy code actions. Returns whether
/// `message` changed.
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
    if let Some(options) = object_at(params, "initializationOptions") {
        options.entry(LAZY_INTENTIONS).or_insert(json!(true));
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
    let entries = params["entries"].as_array()?;
    let names: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        return None;
    }
    let prompt = Prompt {
        level: INFO,
        message: bold(text_or(params, "title", "Choose an action")),
        actions: names,
    };
    let chosen = ask(&prompt)?;
    let entry = entries
        .iter()
        .find(|entry| entry["name"].as_str() == Some(chosen.as_str()))?;
    let command = &entry["command"];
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
    let prompt = Prompt {
        level: WARNING,
        message: conflicts_message(params),
        actions: vec![proceed.to_string(), cancel.to_string()],
    };
    let decision = if ask(&prompt).as_deref() == Some(proceed) {
        "continue"
    } else {
        "cancel"
    };
    json!({ "decision": decision })
}

/// The title, then one line per conflict.
fn conflicts_message(params: &Value) -> String {
    let mut lines = vec![bold(text_or(params, "title", "Conflicts")), String::new()];
    if let Some(conflicts) = params["conflicts"].as_array() {
        lines.extend(conflicts.iter().map(conflict_line));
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
        .flat_map(str::lines)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match conflict_place(&conflict["location"]) {
        Some(place) => format!("- {place}: {message}"),
        None => format!("- {message}"),
    }
}

/// The file name and line (counted from 1) of a conflict's location.
fn conflict_place(location: &Value) -> Option<String> {
    let path = file_uri_to_path(location["uri"].as_str()?)?;
    let name = path.file_name()?.to_str()?.to_string();
    let line = location.pointer("/range/start/line")?.as_u64()?;
    Some(format!("{name}:{}", line + 1))
}

/// The non-empty string under `key` of `params`, or `fallback`.
pub fn text_or<'a>(params: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    params[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(fallback)
}

/// `text` in bold Markdown.
pub fn bold(text: &str) -> String {
    format!("**{}**", text.trim())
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
        assert_eq!(
            params["initializationOptions"],
            json!({ "importInspectionProfile": true, "lazyIntentions": true })
        );
    }

    #[test]
    fn the_users_lazy_intentions_win() {
        let mut initialize = json!({ "id": 0, "method": "initialize", "params": {
            "capabilities": {},
            "initializationOptions": { "lazyIntentions": false }
        } });
        assert!(announce(&mut initialize));
        assert_eq!(
            initialize["params"]["initializationOptions"]["lazyIntentions"],
            json!(false)
        );
        assert_eq!(
            initialize["params"]["capabilities"]["experimental"]["editOptions"],
            json!(true)
        );

        let mut without_options = json!({ "id": 0, "method": "initialize", "params": {
            "capabilities": {}, "initializationOptions": null
        } });
        assert!(announce(&mut without_options));
        assert_eq!(
            without_options["params"]["initializationOptions"],
            json!({ "lazyIntentions": true })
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
