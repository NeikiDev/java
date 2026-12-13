//! Reload the project without restarting the server.
//!
//! The server imports the project again when it gets `intellij/reloadWorkspace`
//! with `initializationOptions` built from the settings as they are now
//! (what JetBrains' VS Code extension sends for "Reload Workspace"). The
//! proxy has them from `initialize` and, after a change of the settings,
//! from [`crate::settings_reload`]. Every reload goes through this module,
//! so two of them never run at once and each one sends the newest options.
//!
//! Zed has no command for a reload, so the proxy offers it where it is
//! needed, as a code action with a command only the proxy knows (named in
//! the `initialize` result, see [`crate::related_tests`]) and as a button
//! on its messages:
//!
//! - In a build file the server gets (`pom.xml`; Gradle files are not sent
//!   to it), always. The server answers code actions there with nothing,
//!   so the proxy answers alone.
//! - In Java files on the `package` line, the one place to find it after a
//!   Gradle file changed. Elsewhere only while it helps: after a failed
//!   import, after a build file was edited, and while the server waits for
//!   a build tool.
//! - On the message about a failed import, and after an edited build file
//!   was saved (with a button to stop asking). When an import starts while
//!   that question is still open, the server has read the saved file
//!   already, and the question's reload button does nothing any more.
//!
//! When a folder has both Maven and Gradle files and no build tool is set,
//! the server asks which one to use and reports the folder as blocked
//! (`intellij/workspaceImportStatus`, reason `ambiguousBuildSystem`). Zed
//! shows the server's question itself. Once the question was dismissed, the
//! proxy says so and offers to ask again: a reload makes the server ask.
//!
//! Clearing the caches is not offered: JetBrains' extension stops the
//! server, deletes its index directory and starts it again, which the proxy
//! cannot do inside Zed. It logs the index directory instead.

use std::{
    collections::HashSet,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use proxy_common::{contract::START_ONLY_OPTIONS, file_uri_to_path, side_channel::LspChannel};
use serde_json::{json, Value};

use crate::{
    documents::document_uri, incoming::Incoming, lsp_info, lsp_warn, message_text::inline,
    output::Output, related_tests,
};

/// The command of the proxy's code actions. The server does not know it.
pub const RELOAD_COMMAND: &str = "javaLspProxy.reloadProject";
const RELOAD_WORKSPACE: &str = "intellij/reloadWorkspace";
const FOLDERS_CHANGED: &str = "workspace/didChangeWorkspaceFolders";
/// How long a reload may take. The server answers when the import is done.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// How long the server may take for its own code actions in a build file.
const ACTIONS_TIMEOUT: Duration = Duration::from_secs(5);
/// The most characters of the server's reason shown for a failed reload.
const MAX_REASON_CHARS: usize = 300;
/// Titles of the actions and buttons.
pub const RELOAD: &str = "Reload project";
const CHOOSE_BUILD_TOOL: &str = "Choose build tool";
const DONT_ASK: &str = "Don't ask again";
/// The kind of the proxy's questions to the editor, part of their ids.
const PROMPT_KIND: &str = "prompt";
const BUILD_FILES: &[&str] = &[
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
];
const AMBIGUOUS_BUILD_SYSTEM: &str = "ambiguousBuildSystem";
/// LSP error codes of a request that was cancelled.
const REQUEST_CANCELLED: i64 = -32800;
const SERVER_CANCELLED: i64 = -32802;
/// LSP `MessageType`s.
pub const ERROR: u64 = 1;
const WARNING: u64 = 2;
const INFO: u64 = 3;

type Channel = LspChannel<Box<dyn Write + Send>>;

#[derive(Clone)]
pub struct ProjectReload {
    channel: Channel,
    output: Output,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// The initialization options as the settings are now: from the
    /// editor's `initialize` request, then from every change of the
    /// settings.
    current_options: Value,
    /// The options of `initialize` or of the last reload asked for: what
    /// the server has, unless that reload failed.
    requested_options: Value,
    /// The folders of the workspace, from `initialize` and the editor's
    /// changes to them.
    workspace_roots: Vec<PathBuf>,
    import_failed: bool,
    /// A folder waits for the user to choose its build tool.
    needs_build_tool: bool,
    build_tool_question_dismissed: bool,
    /// A build file changed since the last import started.
    build_file_edited: bool,
    asks_on_save: AskOnSave,
    /// The ids of the questions the editor has not answered yet.
    open_prompts: HashSet<String>,
    save_prompt: Option<SavePrompt>,
    reloading: bool,
    /// The settings changed while a reload ran: another one follows it.
    reload_again: bool,
}

/// The open question after a build file was saved.
struct SavePrompt {
    id: String,
    /// An import started since it was asked.
    outdated: bool,
}

/// What a reload that is asked for while another one runs leads to.
#[derive(PartialEq)]
enum AfterRunningReload {
    Nothing,
    ReloadAgain,
}

#[derive(Default, PartialEq)]
enum AskOnSave {
    #[default]
    Yes,
    Never,
}

impl ProjectReload {
    pub fn new(channel: Channel, output: Output) -> Self {
        Self {
            channel,
            output,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Look at an editor message; returns whether the proxy answers it
    /// itself, so the server must not see it.
    pub fn handle(&self, incoming: &Incoming) -> bool {
        if incoming.mentions(b"\"initialize\"") && self.remember_initialize(incoming) {
            return false;
        }
        if incoming.mentions(FOLDERS_CHANGED.as_bytes()) && self.folders_changed(incoming) {
            return false;
        }
        if incoming.mentions(RELOAD_COMMAND.as_bytes()) {
            return self.run_command(incoming);
        }
        let mentions_build_file = BUILD_FILES
            .iter()
            .any(|name| incoming.mentions(name.as_bytes()));
        mentions_build_file && self.build_file_message(incoming)
    }

    /// Keep the options and the folders of the `initialize` request;
    /// returns whether `incoming` was it.
    fn remember_initialize(&self, incoming: &Incoming) -> bool {
        let Some(message) = incoming.message() else {
            return false;
        };
        if message["method"] != "initialize" {
            return false;
        }
        let params = &message["params"];
        let mut roots = folder_paths(&params["workspaceFolders"]);
        roots.extend(params["rootUri"].as_str().and_then(file_uri_to_path));
        let mut state = self.state.lock().unwrap();
        state.current_options = params["initializationOptions"].clone();
        state.requested_options = state.current_options.clone();
        state.workspace_roots = roots;
        true
    }

    /// The settings changed: `options` are the initialization options the
    /// server would start with now. Returns whether a reload with them
    /// would change what the server has.
    pub fn options_changed(&self, options: &Value) -> bool {
        let mut state = self.state.lock().unwrap();
        state.current_options = options.clone();
        read_by_reload(options) != read_by_reload(&state.requested_options)
    }

    /// Take over the folders the editor added to or removed from the
    /// workspace; returns whether `incoming` was that notification.
    fn folders_changed(&self, incoming: &Incoming) -> bool {
        let Some(message) = incoming.message() else {
            return false;
        };
        if message["method"] != FOLDERS_CHANGED {
            return false;
        }
        let event = &message["params"]["event"];
        let removed = folder_paths(&event["removed"]);
        let mut state = self.state.lock().unwrap();
        state.workspace_roots.retain(|root| !removed.contains(root));
        state.workspace_roots.extend(folder_paths(&event["added"]));
        true
    }

    /// Whether `path` is inside a folder of the workspace. A path with
    /// `..` is not followed and counts as outside.
    pub fn is_in_workspace(&self, path: &Path) -> bool {
        let leaves_folder = path
            .components()
            .any(|component| component == Component::ParentDir);
        let state = self.state.lock().unwrap();
        !leaves_folder
            && state
                .workspace_roots
                .iter()
                .any(|root| path.starts_with(root))
    }

    fn run_command(&self, incoming: &Incoming) -> bool {
        let Some(message) = incoming.message() else {
            return false;
        };
        let is_reload = message["method"] == "workspace/executeCommand"
            && message["params"]["command"] == RELOAD_COMMAND;
        let Some(id) = message.get("id").filter(|_| is_reload) else {
            return false;
        };
        self.reload();
        self.output
            .send_value(&json!({ "jsonrpc": "2.0", "id": id, "result": null }))
    }

    fn build_file_message(&self, incoming: &Incoming) -> bool {
        let Some(message) = incoming.message() else {
            return false;
        };
        let Some(uri) = document_uri(message).filter(|uri| is_build_file(uri)) else {
            return false;
        };
        match message["method"].as_str() {
            Some("textDocument/didChange") => {
                self.state.lock().unwrap().build_file_edited = true;
                false
            }
            Some("textDocument/didSave") => {
                self.saved(uri);
                false
            }
            Some("textDocument/codeAction") => self.build_file_actions(message),
            _ => false,
        }
    }

    /// Answer a code action request in a build file with the server's
    /// actions and the reload.
    fn build_file_actions(&self, message: &Value) -> bool {
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let params = message["params"].clone();
        if !related_tests::may_offer(&params) {
            return false;
        }
        let reload = self.clone();
        self.output
            .respond_from_worker("build-file-actions", id, move || {
                reload.build_file_action_list(params)
            })
    }

    /// The server's code actions for `params`, with the reload added.
    fn build_file_action_list(&self, params: Value) -> Value {
        let response =
            self.channel
                .send_request("textDocument/codeAction".into(), params, ACTIONS_TIMEOUT);
        let mut actions = response["result"].as_array().cloned().unwrap_or_default();
        let title = if self.state.lock().unwrap().needs_build_tool {
            CHOOSE_BUILD_TOOL
        } else {
            RELOAD
        };
        actions.push(action(title));
        Value::Array(actions)
    }

    /// The reload as a code action in a Java file, on its `package` line or
    /// while it helps.
    pub fn code_action(&self, params: &Value, on_package_line: bool) -> Option<Value> {
        if !related_tests::may_offer(params) {
            return None;
        }
        let state = self.state.lock().unwrap();
        if state.needs_build_tool {
            return Some(action(CHOOSE_BUILD_TOOL));
        }
        let helps = on_package_line || state.import_failed || state.build_file_edited;
        helps.then(|| action(RELOAD))
    }

    /// A build file was saved: offer a reload if it was edited.
    fn saved(&self, uri: &str) {
        let should_ask = {
            let state = self.state.lock().unwrap();
            state.build_file_edited
                && state.asks_on_save == AskOnSave::Yes
                && state.save_prompt.is_none()
                && !state.reloading
        };
        if !should_ask {
            return;
        }
        let name = Path::new(uri)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("A build file");
        let message = format!("{name} changed. Reload the project to apply the change?");
        let id = self.prompt(INFO, &message, &[RELOAD, DONT_ASK]);
        self.state.lock().unwrap().save_prompt = Some(SavePrompt {
            id,
            outdated: false,
        });
    }

    /// The editor answered one of the proxy's requests: act on the button
    /// chosen in one of its questions.
    pub fn answered(&self, message: &Value) {
        let Some(id) = message["id"].as_str() else {
            return;
        };
        let (choice, outdated) = {
            let mut state = self.state.lock().unwrap();
            if !state.open_prompts.remove(id) {
                return;
            }
            let outdated = state
                .save_prompt
                .take_if(|prompt| prompt.id == id)
                .is_some_and(|prompt| prompt.outdated);
            let choice = message.pointer("/result/title").and_then(Value::as_str);
            if choice == Some(DONT_ASK) {
                state.asks_on_save = AskOnSave::Never;
            }
            (choice.map(str::to_string), outdated)
        };
        if !matches!(choice.as_deref(), Some(RELOAD | CHOOSE_BUILD_TOOL)) {
            return;
        }
        if outdated {
            lsp_info!("No reload: the project was imported again after the build file was saved");
            return;
        }
        self.reload();
    }

    /// Server side: a new import started. It reads the build files as they
    /// are now, so a question about a saved one is answered by it.
    pub fn import_started(&self) {
        let mut state = self.state.lock().unwrap();
        state.import_failed = false;
        state.build_file_edited = false;
        if let Some(prompt) = &mut state.save_prompt {
            prompt.outdated = true;
        }
    }

    /// Server side: the import of the whole workspace is done.
    pub fn import_finished(&self, failed: bool) {
        self.state.lock().unwrap().import_failed = failed;
    }

    /// Server side: `intellij/workspaceImportStatus`, the folders whose
    /// import waits for the user.
    pub fn import_status(&self, params: &Value) {
        let (blocked, dismissed) = build_tool_conflict(params);
        let newly_dismissed = {
            let mut state = self.state.lock().unwrap();
            let newly_dismissed = dismissed && !state.build_tool_question_dismissed;
            state.needs_build_tool = blocked;
            state.build_tool_question_dismissed = dismissed;
            newly_dismissed
        };
        if newly_dismissed {
            self.prompt(
                WARNING,
                "Choose a build tool to start the project import.",
                &[CHOOSE_BUILD_TOOL],
            );
        }
    }

    /// Server side: show `message` about a failed import, with a button
    /// that reloads the project.
    pub fn ask_after_failure(&self, message: &str) {
        self.prompt(ERROR, message, &[RELOAD]);
    }

    /// The settings changed: ask `question` with a button that reloads the
    /// project.
    pub fn ask_after_settings_change(&self, question: &str) {
        self.prompt(INFO, question, &[RELOAD]);
    }

    /// Ask the editor `message` with a button per action; returns the id of
    /// the question.
    fn prompt(&self, kind: u64, message: &str, actions: &[&str]) -> String {
        let id = self.channel.next_id(PROMPT_KIND);
        let id_text = id.as_str().unwrap_or_default().to_string();
        self.state
            .lock()
            .unwrap()
            .open_prompts
            .insert(id_text.clone());
        let actions: Vec<Value> = actions
            .iter()
            .map(|title| json!({ "title": title }))
            .collect();
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "window/showMessageRequest",
            "params": { "type": kind, "message": message, "actions": actions }
        }));
        id_text
    }

    /// Ask the server to import the project again, unless it is already
    /// asked.
    pub fn reload(&self) {
        self.start_reload(AfterRunningReload::Nothing);
    }

    /// Ask the server to import the project again because the settings
    /// changed. While a reload runs, another one follows it, so the change
    /// is not lost.
    pub fn reload_for_settings(&self) {
        self.start_reload(AfterRunningReload::ReloadAgain);
    }

    /// The answer of a reload comes when the import is done, so it is
    /// awaited on a thread of its own.
    fn start_reload(&self, when_busy: AfterRunningReload) {
        {
            let mut state = self.state.lock().unwrap();
            if state.reloading {
                state.reload_again |= when_busy == AfterRunningReload::ReloadAgain;
                return;
            }
            state.reloading = true;
        }
        let reload = self.clone();
        let spawned = thread::Builder::new()
            .name("project-reload".into())
            .spawn(move || reload.run_reloads());
        if let Err(error) = spawned {
            lsp_warn!("Cannot start the project reload: {error}");
            self.state.lock().unwrap().reloading = false;
        }
    }

    /// Reload with the options as they are now, and once more for as long
    /// as the settings changed while the last reload ran.
    fn run_reloads(&self) {
        loop {
            let options = {
                let mut state = self.state.lock().unwrap();
                state.requested_options = state.current_options.clone();
                state.requested_options.clone()
            };
            let response = self.channel.send_request(
                RELOAD_WORKSPACE.into(),
                json!({ "initializationOptions": options }),
                RELOAD_TIMEOUT,
            );
            self.report(&response);
            let mut state = self.state.lock().unwrap();
            if !std::mem::take(&mut state.reload_again) {
                state.reloading = false;
                return;
            }
        }
    }

    fn report(&self, response: &Value) {
        let Some(error) = response.get("error") else {
            let import_failed = {
                let mut state = self.state.lock().unwrap();
                state.build_file_edited = false;
                state.import_failed
            };
            // A failed import has its own message.
            if !import_failed {
                self.show(INFO, "Project reloaded.");
            }
            return;
        };
        let code = error["code"].as_i64();
        let reason = error["message"].as_str().unwrap_or("unknown error");
        if matches!(code, Some(REQUEST_CANCELLED | SERVER_CANCELLED)) {
            lsp_info!("The project reload was cancelled: {reason}");
            return;
        }
        let reason = inline(reason, MAX_REASON_CHARS);
        self.show(ERROR, &format!("Reloading the project failed: {reason}"));
    }

    fn show(&self, kind: u64, message: &str) {
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": kind, "message": message }
        }));
    }
}

fn action(title: &str) -> Value {
    json!({
        "title": title,
        "command": { "title": title, "command": RELOAD_COMMAND }
    })
}

/// The part of the initialization options a reload makes the server read
/// again.
fn read_by_reload(options: &Value) -> Value {
    let mut options = options.clone();
    if let Some(options) = options.as_object_mut() {
        for option in START_ONLY_OPTIONS {
            options.remove(option);
        }
    }
    options
}

/// The paths of LSP `WorkspaceFolder`s.
fn folder_paths(folders: &Value) -> Vec<PathBuf> {
    folders
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|folder| folder["uri"].as_str())
        .filter_map(file_uri_to_path)
        .collect()
}

fn is_build_file(uri: &str) -> bool {
    let name = uri.rsplit('/').next().unwrap_or_default();
    BUILD_FILES.contains(&name)
}

/// Whether a folder waits for its build tool to be chosen, and whether the
/// question about it was dismissed.
fn build_tool_conflict(params: &Value) -> (bool, bool) {
    let Some(folders) = params["blockedFolders"].as_array() else {
        return (false, false);
    };
    let conflicts: Vec<&Value> = folders
        .iter()
        .filter(|folder| folder["reason"] == AMBIGUOUS_BUILD_SYSTEM)
        .collect();
    let dismissed = conflicts
        .iter()
        .any(|folder| folder["dismissed"].as_bool() == Some(true));
    (!conflicts.is_empty(), dismissed)
}

/// Server → editor: add the proxy's command to those the server names in
/// its `initialize` result, and log where the server keeps its index.
/// Returns whether `message` changed.
pub fn declare_command(message: &mut Value) -> bool {
    if let Some(index) = message
        .pointer("/result/capabilities/experimental/indexDir")
        .and_then(Value::as_str)
    {
        lsp_info!("Index directory of this project: {index}");
    }
    related_tests::add_command(message, RELOAD_COMMAND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending::PendingResponses;
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};
    use std::{
        io::{self, BufReader},
        sync::{atomic::AtomicU64, mpsc},
    };

    struct ChannelWriter(mpsc::Sender<Vec<u8>>);

    impl Write for ChannelWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(bytes.to_vec());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A [`ProjectReload`] whose server and editor are the test itself.
    struct Session {
        reload: ProjectReload,
        output: Output,
        to_server: mpsc::Receiver<Vec<u8>>,
        to_editor: mpsc::Receiver<Vec<u8>>,
        pending: Arc<PendingResponses>,
    }

    impl Session {
        fn start() -> Self {
            let (server_frames, to_server) = mpsc::channel();
            let (editor_frames, to_editor) = mpsc::channel();
            let pending = Arc::new(PendingResponses::new());
            let writer: Box<dyn Write + Send> = Box::new(ChannelWriter(server_frames));
            let channel = LspChannel {
                writer: Arc::new(Mutex::new(writer)),
                pending: Arc::clone(&pending),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "abc-proxy-".into(),
            };
            let output = Output::start_with_writer(ChannelWriter(editor_frames));
            Self {
                reload: ProjectReload::new(channel, output.clone()),
                output,
                to_server,
                to_editor,
                pending,
            }
        }

        fn editor_sends(&self, message: Value) -> bool {
            self.reload
                .handle(&Incoming::new(encode_lsp(&message).as_bytes()))
        }

        fn editor_answers(&self, id: &str, title: Option<&str>) {
            let result = title.map_or(Value::Null, |title| json!({ "title": title }));
            let answer = json!({ "jsonrpc": "2.0", "id": id, "result": result });
            self.reload.answered(&answer);
        }

        /// The next message the proxy sends to the server.
        fn server_receives(&self) -> Value {
            let frame = self.to_server.recv_timeout(Duration::from_secs(5)).unwrap();
            parse_lsp_content(&frame).unwrap()
        }

        /// The next message the proxy sends to the editor.
        fn editor_receives(&self) -> Value {
            let mut bytes = Vec::new();
            loop {
                bytes.extend(self.to_editor.recv_timeout(Duration::from_secs(5)).unwrap());
                if let Some(message) = parse_lsp_content(&bytes) {
                    return message;
                }
            }
        }

        /// Every message the editor got so far.
        fn editor_received(&self) -> Vec<Value> {
            self.output.shutdown();
            let bytes: Vec<u8> = self.to_editor.try_iter().flatten().collect();
            let mut reader = LspReader::new(BufReader::new(bytes.as_slice()));
            std::iter::from_fn(|| reader.read_message().ok().flatten())
                .filter_map(|raw| parse_lsp_content(&raw))
                .collect()
        }
    }

    fn code_action(id: u64, uri: &str, only: Option<Value>) -> Value {
        let mut context = json!({ "diagnostics": [] });
        if let Some(only) = only {
            context["only"] = only;
        }
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "textDocument/codeAction",
            "params": { "textDocument": { "uri": uri }, "context": context }
        })
    }

    fn notification(method: &str, uri: &str) -> Value {
        json!({ "jsonrpc": "2.0", "method": method, "params": { "textDocument": { "uri": uri } } })
    }

    fn titles(actions: &Value) -> Vec<&str> {
        actions
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_pom_gets_the_reload_after_the_servers_actions() {
        let session = Session::start();
        assert!(session.editor_sends(code_action(4, "file:///p/pom.xml", None)));
        assert!(!session.editor_sends(code_action(
            5,
            "file:///p/pom.xml",
            Some(json!(["source.organizeImports"]))
        )));
        assert!(!session.editor_sends(code_action(6, "file:///p/other.xml", None)));

        let request = session.server_receives();
        assert_eq!(request["method"], json!("textDocument/codeAction"));
        assert_eq!(
            request["params"]["textDocument"]["uri"],
            json!("file:///p/pom.xml")
        );
        session.pending.route(json!({
            "jsonrpc": "2.0", "id": request["id"], "result": [{ "title": "Add dependency" }]
        }));

        let answer = session.editor_receives();
        assert_eq!(answer["id"], json!(4));
        assert_eq!(titles(&answer["result"]), ["Add dependency", RELOAD]);
        assert_eq!(
            answer["result"][1]["command"]["command"],
            json!(RELOAD_COMMAND)
        );
    }

    #[test]
    fn a_pom_gets_the_reload_when_the_server_has_no_actions() {
        let session = Session::start();
        assert!(session.editor_sends(code_action(4, "file:///p/pom.xml", None)));
        let request = session.server_receives();
        session.pending.route(json!({
            "jsonrpc": "2.0", "id": request["id"],
            "error": { "code": -32601, "message": "no actions" }
        }));

        assert_eq!(titles(&session.editor_receives()["result"]), [RELOAD]);
    }

    #[test]
    fn java_files_get_the_reload_only_while_it_helps() {
        let session = Session::start();
        let params = json!({ "context": { "diagnostics": [] } });
        assert_eq!(session.reload.code_action(&params, false), None);
        assert_eq!(
            session.reload.code_action(&params, true),
            Some(action(RELOAD))
        );

        session.reload.import_finished(true);
        assert_eq!(
            session.reload.code_action(&params, false),
            Some(action(RELOAD))
        );
        let on_save = json!({ "context": { "only": ["source"] } });
        assert_eq!(session.reload.code_action(&on_save, true), None);

        session.reload.import_started();
        assert_eq!(session.reload.code_action(&params, false), None);
        session.editor_sends(notification("textDocument/didChange", "file:///p/pom.xml"));
        assert_eq!(
            session.reload.code_action(&params, false),
            Some(action(RELOAD))
        );

        session.reload.import_status(&json!({ "blockedFolders": [
            { "reason": AMBIGUOUS_BUILD_SYSTEM, "dismissed": false }
        ] }));
        assert_eq!(
            session.reload.code_action(&params, false),
            Some(action(CHOOSE_BUILD_TOOL))
        );
    }

    #[test]
    fn the_command_reloads_with_the_options_of_initialize() {
        let session = Session::start();
        let options = json!({ "buildTools": { "file:///p": "maven" } });
        initialize(&session, &options);
        assert!(session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 8, "method": "workspace/executeCommand",
            "params": { "command": RELOAD_COMMAND }
        })));
        let request = session.server_receives();
        assert_eq!(request["method"], json!(RELOAD_WORKSPACE));
        assert_eq!(
            request["params"],
            json!({ "initializationOptions": options })
        );
        // A second reload waits for the first.
        session.reload.reload();
        assert!(session.to_server.try_recv().is_err());

        let answer = json!({ "jsonrpc": "2.0", "id": request["id"], "result": null });
        assert!(session.pending.route(answer).is_none());
        wait_until_reloaded(&session);
        let received = session.editor_received();
        assert_eq!(
            received[0],
            json!({ "jsonrpc": "2.0", "id": 8, "result": null })
        );
        assert_eq!(received[1]["method"], json!("window/showMessage"));
        assert_eq!(received[1]["params"]["message"], json!("Project reloaded."));
    }

    fn initialize(session: &Session, options: &Value) {
        session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "rootUri": "file:///p", "initializationOptions": options }
        }));
    }

    fn wait_until_reloaded(session: &Session) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.reload.state.lock().unwrap().reloading {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
    }

    #[test]
    fn a_reload_sends_the_options_of_the_settings_as_they_are_now() {
        let session = Session::start();
        let maven = json!({ "buildTools": { "file:///p": "maven" } });
        let gradle = json!({ "buildTools": { "file:///p": "gradle" } });
        initialize(&session, &maven);
        assert!(!session.reload.options_changed(&maven));
        assert!(session.reload.options_changed(&gradle));
        // Still true: nothing was reloaded yet.
        assert!(session.reload.options_changed(&gradle));

        session.reload.reload();
        let request = session.server_receives();
        assert_eq!(
            request["params"],
            json!({ "initializationOptions": gradle })
        );
        assert!(!session.reload.options_changed(&gradle));
        assert!(session.reload.options_changed(&maven));
    }

    #[test]
    fn options_read_at_the_start_only_are_no_reason_to_reload() {
        let session = Session::start();
        let options = |case: &str, tool: &str| {
            json!({
                "completion": { "caseSensitivity": case },
                "lazyIntentions": case == "all",
                "buildTools": { "file:///p": tool }
            })
        };
        initialize(&session, &options("firstLetter", "maven"));
        assert!(!session.reload.options_changed(&options("all", "maven")));
        assert!(session.reload.options_changed(&options("all", "gradle")));
    }

    #[test]
    fn settings_that_change_during_a_reload_are_reloaded_after_it() {
        let session = Session::start();
        let options = |tool: &str| json!({ "buildTools": { "file:///p": tool } });
        initialize(&session, &options("maven"));
        session.reload.options_changed(&options("gradle"));
        session.reload.reload_for_settings();
        let first = session.server_receives();

        session.reload.options_changed(&options("bazel"));
        session.reload.reload_for_settings();
        session.reload.reload_for_settings();
        assert!(session.to_server.try_recv().is_err(), "one at a time");

        session
            .pending
            .route(json!({ "jsonrpc": "2.0", "id": first["id"], "result": null }));
        let second = session.server_receives();
        assert_eq!(
            second["params"],
            json!({ "initializationOptions": options("bazel") })
        );
        session
            .pending
            .route(json!({ "jsonrpc": "2.0", "id": second["id"], "result": null }));
        wait_until_reloaded(&session);
        assert!(session.to_server.try_recv().is_err(), "no third reload");
    }

    #[test]
    fn other_commands_are_left_to_the_server() {
        let session = Session::start();
        assert!(!session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 8, "method": "workspace/executeCommand",
            "params": { "command": "intellij.build", "arguments": [RELOAD_COMMAND] }
        })));
    }

    #[test]
    fn a_failed_reload_is_shown_and_a_cancelled_one_is_not() {
        let session = Session::start();
        session
            .reload
            .report(&json!({ "error": { "code": -32603, "message": "no model\nfor [a](b)" } }));
        session
            .reload
            .report(&json!({ "error": { "code": REQUEST_CANCELLED, "message": "x" } }));
        let received = session.editor_received();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0]["params"],
            json!({
                "type": ERROR,
                "message": "Reloading the project failed: no model for \\[a\\](b)"
            })
        );
    }

    #[test]
    fn a_build_file_that_names_the_folder_notification_is_still_a_build_file() {
        let session = Session::start();
        let mut change = notification("textDocument/didChange", "file:///p/pom.xml");
        change["params"]["contentChanges"] = json!([{ "text": FOLDERS_CHANGED }]);
        session.editor_sends(change);
        assert!(session.reload.state.lock().unwrap().build_file_edited);
    }

    #[test]
    fn saving_an_edited_build_file_asks_once_until_answered() {
        let session = Session::start();
        let pom = "file:///p/pom.xml";
        // Saved without a change: nothing to ask.
        session.editor_sends(notification("textDocument/didSave", pom));
        session.editor_sends(notification("textDocument/didChange", pom));
        session.editor_sends(notification("textDocument/didSave", pom));
        session.editor_sends(notification("textDocument/didSave", pom));
        session.editor_answers("abc-proxy-prompt-1", None);
        session.editor_sends(notification("textDocument/didSave", pom));
        session.editor_answers("abc-proxy-prompt-2", Some(DONT_ASK));
        session.editor_sends(notification("textDocument/didSave", pom));
        let received = session.editor_received();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0]["id"], json!("abc-proxy-prompt-1"));
        assert_eq!(received[0]["method"], json!("window/showMessageRequest"));
        assert_eq!(
            received[0]["params"]["message"],
            json!("pom.xml changed. Reload the project to apply the change?")
        );
        assert_eq!(
            titles(&received[0]["params"]["actions"]),
            [RELOAD, DONT_ASK]
        );
        assert_eq!(received[1]["id"], json!("abc-proxy-prompt-2"));
    }

    #[test]
    fn a_save_question_answered_after_the_next_import_does_not_reload() {
        let session = Session::start();
        let pom = "file:///p/pom.xml";
        session.editor_sends(notification("textDocument/didChange", pom));
        session.editor_sends(notification("textDocument/didSave", pom));
        session.reload.import_started();
        session.editor_answers("abc-proxy-prompt-1", Some(RELOAD));
        assert!(session.to_server.try_recv().is_err());

        // The next question is a new one, and "Don't ask again" still counts
        // when it is answered late.
        session.editor_sends(notification("textDocument/didChange", pom));
        session.editor_sends(notification("textDocument/didSave", pom));
        session.reload.import_started();
        session.editor_answers("abc-proxy-prompt-2", Some(DONT_ASK));
        session.editor_sends(notification("textDocument/didChange", pom));
        session.editor_sends(notification("textDocument/didSave", pom));
        assert_eq!(session.editor_received().len(), 2);
    }

    #[test]
    fn a_reload_that_ends_in_a_failed_import_is_not_called_reloaded() {
        let session = Session::start();
        session.reload.import_finished(true);
        session.reload.report(&json!({ "result": null }));
        assert!(session.editor_received().is_empty());
    }

    #[test]
    fn the_workspace_is_the_folders_the_editor_names() {
        let session = Session::start();
        let inside = |path: &str| session.reload.is_in_workspace(Path::new(path));
        assert!(!inside("/p/pom.xml"), "no folder is known yet");
        session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "rootUri": "file:///p",
                "workspaceFolders": [{ "uri": "file:///q/my%20app", "name": "app" }]
            }
        }));
        assert!(inside("/p/pom.xml"));
        assert!(inside("/q/my app/sub/build.gradle"));
        assert!(!inside("/q/pom.xml"));
        assert!(!inside("/pom.xml"));
        assert!(!inside("/p/../etc/pom.xml"));
        assert!(!inside("/px/pom.xml"));

        assert!(!session.editor_sends(json!({
            "jsonrpc": "2.0", "method": FOLDERS_CHANGED,
            "params": { "event": {
                "added": [{ "uri": "file:///r", "name": "r" }],
                "removed": [{ "uri": "file:///p", "name": "p" }]
            } }
        })));
        assert!(inside("/r/pom.xml"));
        assert!(!inside("/p/pom.xml"));
    }

    #[test]
    fn the_reload_button_reloads() {
        let session = Session::start();
        session
            .reload
            .ask_after_failure("The project import failed: x");
        session.editor_answers("abc-proxy-other-9", Some(RELOAD));
        assert!(session.to_server.try_recv().is_err(), "not a question");
        session.editor_answers("abc-proxy-prompt-1", Some(RELOAD));
        assert_eq!(session.server_receives()["method"], json!(RELOAD_WORKSPACE));
        let received = session.editor_received();
        assert_eq!(received[0]["params"]["type"], json!(ERROR));
        assert_eq!(titles(&received[0]["params"]["actions"]), [RELOAD]);
    }

    #[test]
    fn a_dismissed_build_tool_question_is_asked_about_once() {
        let session = Session::start();
        let status = |dismissed: bool| {
            json!({ "blockedFolders": [
                { "reason": "other" },
                { "reason": AMBIGUOUS_BUILD_SYSTEM, "dismissed": dismissed }
            ] })
        };
        session.reload.import_status(&status(false));
        session.reload.import_status(&status(true));
        session.reload.import_status(&status(true));
        session
            .reload
            .import_status(&json!({ "blockedFolders": [] }));
        assert!(!session.reload.state.lock().unwrap().needs_build_tool);
        let received = session.editor_received();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0]["params"]["type"], json!(WARNING));
        assert_eq!(
            titles(&received[0]["params"]["actions"]),
            [CHOOSE_BUILD_TOOL]
        );
    }

    #[test]
    fn the_command_is_declared_once() {
        let mut initialize = json!({ "id": 0, "result": { "capabilities": {
            "experimental": { "indexDir": "/caches/index" }
        } } });
        assert!(declare_command(&mut initialize));
        assert!(!declare_command(&mut initialize));
        assert_eq!(
            initialize["result"]["capabilities"]["executeCommandProvider"]["commands"],
            json!([RELOAD_COMMAND])
        );
    }

    #[test]
    fn build_files_are_known_by_name() {
        assert!(is_build_file("file:///p/pom.xml"));
        assert!(is_build_file("file:///p/app/build.gradle.kts"));
        assert!(!is_build_file("file:///p/my-pom.xml"));
        assert!(!is_build_file("file:///p/src/Build.java"));
    }
}
