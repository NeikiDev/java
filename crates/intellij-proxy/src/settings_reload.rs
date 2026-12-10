//! `intellij.workspace.reloadOnBuildFileSave`: settings the server reads at
//! its start, applied while it runs.
//!
//! The server reads the build tool, JDK, project and Bazel settings from its
//! initialization options, once. JetBrains' VS Code extension reloads the
//! workspace (`intellij/reloadWorkspace` with options built from the
//! settings as they are now) when the file holding those settings,
//! `.vscode/settings.json`, is saved. Build files are not part of it: the
//! server watches them itself, and a reload on their save would import the
//! project twice.
//!
//! Zed keeps the server running when `lsp.intellij.settings` change and
//! sends `workspace/didChangeConfiguration` with the extension's workspace
//! configuration instead. The extension puts the initialization options it
//! would start the server with now into it
//! ([`CURRENT_INITIALIZATION_OPTIONS_KEY`]). Zed sends the notification on
//! any change of its settings, so the proxy only acts when those options
//! differ from the ones the server has, from `initialize` or the last
//! reload:
//!
//! - `always` (the default): reload the workspace with them,
//! - `prompt`: tell the user once that a restart applies them (the proxy
//!   has no way to ask and wait for the answer),
//! - `never`: nothing.
//!
//! The notification itself goes on to the server unchanged.

use std::{io::Write, sync::Mutex, thread, time::Duration};

use proxy_common::contract::{
    WorkspaceReload, CURRENT_INITIALIZATION_OPTIONS_KEY, WORKSPACE_RELOAD_SETTING,
};
use proxy_common::side_channel::LspChannel;
use serde_json::{json, Value};

use crate::{incoming::Incoming, lsp_info, lsp_warn, output::Output};

const DID_CHANGE_CONFIGURATION: &str = "workspace/didChangeConfiguration";
const RELOAD_WORKSPACE: &str = "intellij/reloadWorkspace";
/// A reload imports the project again, which can take minutes. Giving up
/// cancels the request.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// LSP `MessageType.Error`.
const ERROR: u64 = 1;
/// LSP `MessageType.Info`.
const INFO: u64 = 3;
/// LSP `RequestCancelled` and `ServerCancelled`: the request was dropped,
/// not failed. JetBrains' extension says nothing about them either.
const CANCELLED: [i64; 2] = [-32800, -32802];

const RESTART_HINT: &str = "The IntelliJ settings that are read at server start changed. Run \
`editor: restart language server` to apply them, or set \
`intellij.workspace.reloadOnBuildFileSave` to \"always\" to reload the workspace by itself.";

pub struct SettingsReload<W> {
    channel: LspChannel<W>,
    output: Output,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The initialization options the server has.
    applied: Option<Value>,
    /// The options the user was last told about (`prompt`).
    announced: Option<Value>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Nothing,
    Reload,
    Announce,
}

impl State {
    fn next_action(&mut self, options: &Value, mode: WorkspaceReload) -> Action {
        if self.applied.as_ref() == Some(options) {
            return Action::Nothing;
        }
        match mode {
            WorkspaceReload::Always => {
                self.applied = Some(options.clone());
                Action::Reload
            }
            WorkspaceReload::Prompt if self.announced.as_ref() != Some(options) => {
                self.announced = Some(options.clone());
                Action::Announce
            }
            _ => Action::Nothing,
        }
    }
}

impl<W: Write + Send + 'static> SettingsReload<W> {
    pub fn new(channel: LspChannel<W>, output: Output) -> Self {
        Self {
            channel,
            output,
            state: Mutex::new(State::default()),
        }
    }

    /// Look at an editor message. It goes on to the server either way.
    pub fn observe(&self, incoming: &Incoming) {
        if !incoming.mentions(b"\"initialize\"")
            && !incoming.mentions(DID_CHANGE_CONFIGURATION.as_bytes())
        {
            return;
        }
        let Some(message) = incoming.message() else {
            return;
        };
        match message["method"].as_str() {
            Some("initialize") => {
                let options = message["params"]["initializationOptions"].clone();
                self.state.lock().unwrap().applied = Some(options);
            }
            Some(DID_CHANGE_CONFIGURATION) => {
                self.settings_changed(&message["params"]["settings"]);
            }
            _ => {}
        }
    }

    fn settings_changed(&self, settings: &Value) {
        let Some(options) = settings.get(CURRENT_INITIALIZATION_OPTIONS_KEY) else {
            return;
        };
        let mode = settings
            .get(WORKSPACE_RELOAD_SETTING)
            .and_then(Value::as_str)
            .and_then(WorkspaceReload::from_setting_value)
            .unwrap_or_default();
        let action = self.state.lock().unwrap().next_action(options, mode);
        match action {
            Action::Nothing => {}
            Action::Reload => self.reload(options.clone()),
            Action::Announce => show_message(&self.output, INFO, RESTART_HINT),
        }
    }

    fn reload(&self, options: Value) {
        lsp_info!("The IntelliJ settings changed: reloading the workspace");
        let channel = self.channel.clone();
        let output = self.output.clone();
        thread::spawn(move || {
            let response = send_reload_workspace(&channel, options);
            if let Some(failure) = reload_failure(&response) {
                lsp_warn!("Reloading the workspace failed: {failure}");
                show_message(
                    &output,
                    ERROR,
                    &format!("Reloading the workspace failed: {failure}"),
                );
            }
        });
    }
}

/// Ask the server to import the workspace again with `options`, the way
/// JetBrains' VS Code extension does. Returns the server's response, or an
/// error response once [`RELOAD_TIMEOUT`] has passed.
pub fn send_reload_workspace<W: Write>(channel: &LspChannel<W>, options: Value) -> Value {
    channel.send_request(
        RELOAD_WORKSPACE.into(),
        json!({ "initializationOptions": options }),
        RELOAD_TIMEOUT,
    )
}

/// The error message of a failed reload; `None` when it succeeded or was
/// cancelled.
fn reload_failure(response: &Value) -> Option<String> {
    let error = response.get("error")?;
    let code = error["code"].as_i64().unwrap_or_default();
    if CANCELLED.contains(&code) {
        return None;
    }
    let message = error["message"].as_str().unwrap_or("unknown error");
    Some(message.to_string())
}

fn show_message(output: &Output, kind: u64, text: &str) {
    output.send_value(&json!({
        "jsonrpc": "2.0",
        "method": "window/showMessage",
        "params": { "type": kind, "message": text }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::{
        encode_lsp, parse_lsp_content, pending::PendingResponses, tcp::connected_streams, LspReader,
    };
    use std::{
        net::TcpStream,
        sync::{atomic::AtomicU64, Arc},
    };

    fn options(build_tool: &str) -> Value {
        json!({ "buildTools": { "file:///p": build_tool } })
    }

    #[test]
    fn unchanged_options_need_nothing() {
        let mut state = State {
            applied: Some(options("maven")),
            ..State::default()
        };
        for mode in WorkspaceReload::ALL {
            assert_eq!(state.next_action(&options("maven"), mode), Action::Nothing);
        }
    }

    #[test]
    fn changed_options_are_reloaded_once() {
        let mut state = State {
            applied: Some(options("maven")),
            ..State::default()
        };
        let changed = options("gradle");
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Always),
            Action::Reload
        );
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Always),
            Action::Nothing
        );
    }

    #[test]
    fn prompt_announces_each_change_once_and_never_does_nothing() {
        let mut state = State {
            applied: Some(options("maven")),
            ..State::default()
        };
        let changed = options("gradle");
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Never),
            Action::Nothing
        );
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Prompt),
            Action::Announce
        );
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Prompt),
            Action::Nothing
        );
        // Not applied by a prompt: switching to `always` still reloads.
        assert_eq!(
            state.next_action(&changed, WorkspaceReload::Always),
            Action::Reload
        );
    }

    #[test]
    fn failures_are_reported_unless_cancelled() {
        assert_eq!(reload_failure(&json!({ "id": 1, "result": null })), None);
        let cancelled = json!({ "id": 1, "error": { "code": -32800, "message": "x" } });
        assert_eq!(reload_failure(&cancelled), None);
        let failed = json!({ "id": 1, "error": { "code": -32603, "message": "no project" } });
        assert_eq!(reload_failure(&failed), Some("no project".to_string()));
    }

    /// A [`SettingsReload`] whose server and editor are the test itself.
    struct Session {
        reload: SettingsReload<TcpStream>,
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
                owned_id_prefix: "test-".into(),
            };
            let output = Output::start_with_writer(to_editor);
            Self {
                reload: SettingsReload::new(channel, output.clone()),
                server: LspReader::new(server),
                editor: LspReader::new(editor),
                pending,
                output,
            }
        }

        fn editor_sends(&self, message: Value) {
            self.reload
                .observe(&Incoming::new(encode_lsp(&message).as_bytes()));
        }

        fn initialize(&self, options: Value) {
            self.editor_sends(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": { "initializationOptions": options }
            }));
        }

        fn settings_change(&self, mode: &str, options: Value) {
            self.editor_sends(json!({
                "jsonrpc": "2.0",
                "method": DID_CHANGE_CONFIGURATION,
                "params": { "settings": {
                    WORKSPACE_RELOAD_SETTING: mode,
                    CURRENT_INITIALIZATION_OPTIONS_KEY: options
                } }
            }));
        }

        fn server_receives(&mut self) -> Value {
            parse_lsp_content(&self.server.read_message().unwrap().unwrap()).unwrap()
        }

        fn editor_receives(&mut self) -> Value {
            parse_lsp_content(&self.editor.read_message().unwrap().unwrap()).unwrap()
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.output.shutdown();
        }
    }

    #[test]
    fn a_settings_change_reloads_the_workspace_with_the_new_options() {
        let mut session = Session::start();
        session.initialize(options("maven"));
        // Zed sends the configuration right after the start: same options.
        session.settings_change("always", options("maven"));
        session.settings_change("always", options("gradle"));

        let request = session.server_receives();
        assert_eq!(request["method"], json!(RELOAD_WORKSPACE));
        assert_eq!(
            request["params"],
            json!({ "initializationOptions": options("gradle") })
        );
        let failed = json!({
            "jsonrpc": "2.0", "id": request["id"],
            "error": { "code": -32603, "message": "no project" }
        });
        assert!(session.pending.route(failed).is_none());
        let shown = session.editor_receives();
        assert_eq!(shown["method"], json!("window/showMessage"));
        assert_eq!(shown["params"]["type"], json!(ERROR));
    }

    #[test]
    fn prompt_tells_the_user_to_restart() {
        let mut session = Session::start();
        session.initialize(options("maven"));
        session.settings_change("prompt", options("gradle"));

        let shown = session.editor_receives();
        assert_eq!(shown["method"], json!("window/showMessage"));
        assert_eq!(shown["params"]["type"], json!(INFO));
        assert!(shown["params"]["message"]
            .as_str()
            .unwrap()
            .contains("editor: restart language server"));
    }
}
