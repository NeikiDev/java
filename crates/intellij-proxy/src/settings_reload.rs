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
//! differ from the ones of `initialize` or of the last reload, in a part
//! the server reads again on a reload (the completion settings are not):
//!
//! - `always` (the default): reload the workspace with them,
//! - `prompt`: ask once per change whether to reload,
//! - `never`: nothing.
//!
//! The reload itself is [`crate::project_reload`]'s, which also takes the
//! new options for every later reload, whatever the mode. A reload that
//! failed is not tried again by itself for the same settings: the next
//! "Reload project" or change of the settings does that.
//!
//! The notification itself goes on to the server unchanged.

use std::sync::Mutex;

use proxy_common::contract::{
    WorkspaceReload, CURRENT_INITIALIZATION_OPTIONS_KEY, WORKSPACE_RELOAD_SETTING,
};
use serde_json::Value;

use crate::{incoming::Incoming, lsp_info, lsp_warn, project_reload::ProjectReload};

const DID_CHANGE_CONFIGURATION: &str = "workspace/didChangeConfiguration";
const QUESTION: &str = "The IntelliJ settings that are read at server start changed. Reload the \
project to apply them?";

pub struct SettingsReload {
    reload: ProjectReload,
    /// The options the user was last asked about (`prompt`).
    asked_about: Mutex<Option<Value>>,
}

impl SettingsReload {
    pub fn new(reload: ProjectReload) -> Self {
        Self {
            reload,
            asked_about: Mutex::new(None),
        }
    }

    /// Look at an editor message. It goes on to the server either way.
    pub fn observe(&self, incoming: &Incoming) {
        if !incoming.mentions(DID_CHANGE_CONFIGURATION.as_bytes()) {
            return;
        }
        let Some(message) = incoming.message() else {
            return;
        };
        if message["method"] == DID_CHANGE_CONFIGURATION {
            self.settings_changed(&message["params"]["settings"]);
        }
    }

    fn settings_changed(&self, settings: &Value) {
        let Some(options) = settings.get(CURRENT_INITIALIZATION_OPTIONS_KEY) else {
            return;
        };
        if !self.reload.options_changed(options) {
            *self.asked_about.lock().unwrap() = None;
            return;
        }
        match reload_mode(settings) {
            Some(WorkspaceReload::Always) => {
                lsp_info!("The IntelliJ settings changed: reloading the project");
                self.reload.reload_for_settings();
            }
            Some(WorkspaceReload::Prompt) => self.ask(options),
            Some(WorkspaceReload::Never) => {}
            None => lsp_warn!(
                "Unknown value of {WORKSPACE_RELOAD_SETTING}: the changed settings are not applied"
            ),
        }
    }

    /// Ask once per change whether to reload with `options`.
    fn ask(&self, options: &Value) {
        let mut asked_about = self.asked_about.lock().unwrap();
        if asked_about.as_ref() == Some(options) {
            return;
        }
        *asked_about = Some(options.clone());
        self.reload.ask_after_settings_change(QUESTION);
    }
}

/// The mode the settings name: the default when they name none, `None` for
/// a value that is not a mode.
fn reload_mode(settings: &Value) -> Option<WorkspaceReload> {
    match settings.get(WORKSPACE_RELOAD_SETTING) {
        None | Some(Value::Null) => Some(WorkspaceReload::default()),
        Some(value) => value.as_str().and_then(WorkspaceReload::from_setting_value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Output;
    use proxy_common::{
        encode_lsp, parse_lsp_content, pending::PendingResponses, side_channel::LspChannel,
    };
    use serde_json::json;
    use std::{
        io::{self, Write},
        sync::{atomic::AtomicU64, mpsc, Arc},
        time::Duration,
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

    fn options(build_tool: &str) -> Value {
        json!({ "buildTools": { "file:///p": build_tool } })
    }

    /// A [`SettingsReload`] whose server and editor are the test itself.
    struct Session {
        settings: SettingsReload,
        reload: ProjectReload,
        to_server: mpsc::Receiver<Vec<u8>>,
        to_editor: mpsc::Receiver<Vec<u8>>,
        pending: Arc<PendingResponses>,
        output: Output,
    }

    impl Session {
        fn start(initial: Value) -> Self {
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
            let reload = ProjectReload::new(channel, output.clone());
            let initialize = encode_lsp(&json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": { "initializationOptions": initial }
            }));
            reload.handle(&Incoming::new(initialize.as_bytes()));
            Self {
                settings: SettingsReload::new(reload.clone()),
                reload,
                to_server,
                to_editor,
                pending,
                output,
            }
        }

        fn settings_change(&self, mode: Value, options: Value) {
            let message = json!({
                "jsonrpc": "2.0",
                "method": DID_CHANGE_CONFIGURATION,
                "params": { "settings": {
                    WORKSPACE_RELOAD_SETTING: mode,
                    CURRENT_INITIALIZATION_OPTIONS_KEY: options
                } }
            });
            self.settings
                .observe(&Incoming::new(encode_lsp(&message).as_bytes()));
        }

        fn server_receives(&self) -> Value {
            let frame = self.to_server.recv_timeout(Duration::from_secs(5)).unwrap();
            parse_lsp_content(&frame).unwrap()
        }

        fn server_got_nothing(&self) -> bool {
            self.to_server.try_recv().is_err()
        }

        /// The questions the user was asked so far.
        fn asked(&self) -> Vec<Value> {
            self.output.shutdown();
            let bytes: Vec<u8> = self.to_editor.try_iter().flatten().collect();
            let mut reader = proxy_common::LspReader::new(io::BufReader::new(bytes.as_slice()));
            std::iter::from_fn(|| reader.read_message().ok().flatten())
                .filter_map(|raw| parse_lsp_content(&raw))
                .filter(|message| message["method"] == "window/showMessageRequest")
                .collect()
        }
    }

    #[test]
    fn a_settings_change_reloads_the_project_with_the_new_options_once() {
        let session = Session::start(options("maven"));
        // Zed sends the configuration right after the start: same options.
        session.settings_change(json!("always"), options("maven"));
        assert!(session.server_got_nothing());

        session.settings_change(json!("always"), options("gradle"));
        let request = session.server_receives();
        assert_eq!(request["method"], json!("intellij/reloadWorkspace"));
        assert_eq!(
            request["params"],
            json!({ "initializationOptions": options("gradle") })
        );
        let failed = json!({
            "jsonrpc": "2.0", "id": request["id"],
            "error": { "code": -32603, "message": "no project" }
        });
        assert!(session.pending.route(failed).is_none());
        // The same settings again, as Zed sends them on any other change:
        // not tried again by itself.
        session.settings_change(json!("always"), options("gradle"));
        session.settings_change(Value::Null, options("gradle"));
        assert!(session.server_got_nothing());
    }

    #[test]
    fn prompt_asks_once_per_change_and_its_button_reloads() {
        let session = Session::start(options("maven"));
        session.settings_change(json!("never"), options("gradle"));
        session.settings_change(json!("prompt"), options("gradle"));
        session.settings_change(json!("prompt"), options("gradle"));
        // Back to what the server has, then changed again: asked again.
        session.settings_change(json!("prompt"), options("maven"));
        session.settings_change(json!("prompt"), options("gradle"));
        assert!(session.server_got_nothing());

        let answer = json!({
            "jsonrpc": "2.0", "id": "abc-proxy-prompt-2",
            "result": { "title": "Reload project" }
        });
        session.reload.answered(encode_lsp(&answer).as_bytes());
        assert_eq!(
            session.server_receives()["params"],
            json!({ "initializationOptions": options("gradle") })
        );
        let asked = session.asked();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[0]["params"]["message"], json!(QUESTION));
        assert_eq!(
            asked[0]["params"]["actions"],
            json!([{ "title": "Reload project" }])
        );
    }

    #[test]
    fn a_value_that_is_no_mode_applies_nothing() {
        let session = Session::start(options("maven"));
        session.settings_change(json!("sometimes"), options("gradle"));
        session.settings_change(json!(true), options("gradle"));
        assert!(session.server_got_nothing());
        assert!(session.asked().is_empty());
        assert_eq!(reload_mode(&json!({})), Some(WorkspaceReload::Always));
    }

    #[test]
    fn a_configuration_without_the_options_is_left_alone() {
        let session = Session::start(options("maven"));
        let message = json!({
            "jsonrpc": "2.0",
            "method": DID_CHANGE_CONFIGURATION,
            "params": { "settings": { WORKSPACE_RELOAD_SETTING: "always" } }
        });
        session
            .settings
            .observe(&Incoming::new(encode_lsp(&message).as_bytes()));
        assert!(session.server_got_nothing());
    }
}
