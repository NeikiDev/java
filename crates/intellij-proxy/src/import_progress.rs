//! IntelliJ mode: the Maven or Gradle import as progress in Zed's status bar.
//!
//! While it imports a project the server sends its own notifications, which
//! Zed does not know and only writes to its log as "unhandled":
//!
//! - `intellij/importLog`: one line of the build tool's output. `started`
//!   is set on the line that starts the import of a folder and `failed` on
//!   the one that ends it without a result. `succeeded` comes once, when
//!   the whole workspace is done, also when a folder of it failed.
//! - `intellij/workspaceImportState`: the state of the import, `phase`
//!   `FINISHED` once the whole workspace is done.
//! - `intellij/workspaceImportStatus`: the folders whose import waits for
//!   the user, see [`crate::project_reload`].
//!
//! The proxy turns them into standard work done progress (`$/progress`,
//! after `window/workDoneProgress/create`), which Zed shows in its status
//! bar, and passes every log line on as `window/logMessage`, so the build
//! output is readable in the server's log. The progress lasts until the
//! last folder is done: one that fails does not end it for the others.
//!
//! A failed import is shown as a message with its first error lines and a
//! button that reloads the project; when more folders fail in the same
//! import, only the first one is shown that way. The errors that name a
//! line of a build file ([`crate::build_errors`]) also become diagnostics
//! on that file, until the next import starts, when the file is in a folder
//! of the workspace. For that the proxy keeps the last lines of the build
//! output. The error lines are the build tool's text, so the message shows
//! them as a code block.

use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use proxy_common::{contains_subslice, path_to_file_uri};
use serde_json::{json, Value};

use crate::{
    build_errors,
    message_text::{code_block, cut},
    output::Output,
    project_reload::{ProjectReload, ERROR},
};

const IMPORT_LOG: &str = "intellij/importLog";
const IMPORT_STATE: &str = "intellij/workspaceImportState";
const IMPORT_STATUS: &str = "intellij/workspaceImportStatus";
const TITLE: &str = "Importing project";
/// Log lines shown in the status bar at most this often; a Maven import
/// writes hundreds of them per second.
const REPORT_INTERVAL: Duration = Duration::from_millis(500);
/// Longer lines are cut for the status bar (the log keeps them whole).
const MAX_REPORT_CHARS: usize = 120;
/// The most of a failure's text shown as a message.
const MAX_FAILURE_CHARS: usize = 500;
/// The most error lines shown in that message.
const MAX_SUMMARY_LINES: usize = 3;
/// The last lines of the build output kept to find the errors in. Maven and
/// Gradle write them at the end.
const MAX_RECENT_LINES: usize = 300;
/// LSP `MessageType.Info`.
const INFO: u64 = 3;
/// The diagnostics' source when the server does not name the build tool.
const DEFAULT_SOURCE: &str = "import";

pub struct ImportProgress {
    output: Output,
    id_prefix: String,
    counter: AtomicU64,
    state: Mutex<State>,
    reload: ProjectReload,
    /// The build files that got diagnostics from the last failure.
    files_with_errors: Mutex<Vec<String>>,
}

#[derive(Default)]
struct State {
    /// The token of the progress shown now.
    token: Option<String>,
    last_report: Option<Instant>,
    /// The folders that started importing and have not failed.
    importing: usize,
    has_failure: bool,
    /// The last lines of the build output.
    recent: VecDeque<String>,
}

impl ImportProgress {
    /// `owned_id_prefix` is the start of every request id the proxy owns
    /// (`<proxy id>-proxy-`).
    pub fn new(output: Output, owned_id_prefix: &str, reload: ProjectReload) -> Self {
        Self {
            output,
            id_prefix: format!("{owned_id_prefix}progress-"),
            counter: AtomicU64::new(1),
            state: Mutex::new(State::default()),
            reload,
            files_with_errors: Mutex::new(Vec::new()),
        }
    }

    /// Whether a raw server message may be one this module handles.
    pub fn may_concern(raw: &[u8]) -> bool {
        contains_subslice(raw, IMPORT_LOG.as_bytes())
            || contains_subslice(raw, IMPORT_STATE.as_bytes())
            || contains_subslice(raw, IMPORT_STATUS.as_bytes())
    }

    /// Handle a server notification; returns whether it was one of the
    /// import's, which the editor then does not get as it is.
    pub fn handle(&self, message: &Value) -> bool {
        let params = &message["params"];
        match message.get("method").and_then(Value::as_str) {
            Some(IMPORT_LOG) => self.log_line(params),
            Some(IMPORT_STATE) => self.state_changed(params),
            Some(IMPORT_STATUS) => self.reload.import_status(params),
            _ => return false,
        }
        true
    }

    fn log_line(&self, params: &Value) {
        let text = params["message"].as_str().unwrap_or_default();
        let flag = |name: &str| params[name].as_bool().unwrap_or(false);
        let kind = params["type"].as_u64().unwrap_or(INFO);
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": { "type": kind, "message": format!("[import] {text}") },
        }));
        if flag("started") {
            self.begin(text);
            self.remember(text);
        } else if flag("succeeded") {
            self.end();
        } else if flag("failed") {
            self.remember(text);
            self.folder_failed(text, params["tool"].as_str());
        } else {
            self.remember(text);
            self.report(text);
        }
    }

    /// Keep the lines of `text` among the last ones of the build output.
    fn remember(&self, text: &str) {
        let mut state = self.state.lock().unwrap();
        for line in text.lines() {
            if state.recent.len() == MAX_RECENT_LINES {
                state.recent.pop_front();
            }
            state.recent.push_back(line.to_string());
        }
    }

    fn state_changed(&self, params: &Value) {
        if params["phase"].as_str() == Some("FINISHED") {
            self.end();
        }
    }

    /// Start a progress, or report on the one already shown when another
    /// folder starts importing.
    fn begin(&self, text: &str) {
        let mut state = self.state.lock().unwrap();
        state.importing += 1;
        if state.token.is_some() {
            drop(state);
            self.report(text);
            return;
        }
        state.recent.clear();
        self.clear_errors();
        self.reload.import_started();
        let token = format!(
            "{}{}",
            self.id_prefix,
            self.counter.fetch_add(1, Ordering::Relaxed)
        );
        self.send(json!({
            "jsonrpc": "2.0",
            "id": token,
            "method": "window/workDoneProgress/create",
            "params": { "token": token },
        }));
        self.send(progress(
            &token,
            json!({ "kind": "begin", "title": TITLE, "message": short(text) }),
        ));
        state.token = Some(token);
        state.last_report = Some(Instant::now());
    }

    fn report(&self, text: &str) {
        let mut state = self.state.lock().unwrap();
        let Some(token) = state.token.clone() else {
            return;
        };
        let now = Instant::now();
        let is_due = state
            .last_report
            .is_none_or(|last| now.duration_since(last) >= REPORT_INTERVAL);
        if !is_due || text.trim().is_empty() {
            return;
        }
        state.last_report = Some(now);
        self.send(progress(
            &token,
            json!({ "kind": "report", "message": short(text) }),
        ));
    }

    /// The import of a folder failed; the progress ends with the last
    /// folder. The lines kept so far are this folder's, so the next one
    /// starts without them.
    fn folder_failed(&self, text: &str, tool: Option<&str>) {
        let (is_first, is_last, lines) = {
            let mut state = self.state.lock().unwrap();
            let is_first = !state.has_failure;
            state.has_failure = true;
            state.importing = state.importing.saturating_sub(1);
            let lines: Vec<String> = state.recent.drain(..).collect();
            (is_first, state.importing == 0, lines)
        };
        self.publish_errors(&lines, tool.unwrap_or(DEFAULT_SOURCE));
        if is_last {
            self.end();
        }
        if is_first {
            self.show_failure(text, &lines);
        }
    }

    /// End the progress shown, if any: the whole workspace is done.
    fn end(&self) {
        let ended = std::mem::take(&mut *self.state.lock().unwrap());
        let Some(token) = ended.token else {
            return;
        };
        self.reload.import_finished(ended.has_failure);
        let text = if ended.has_failure {
            "Import finished with errors"
        } else {
            "Project imported"
        };
        self.send(progress(&token, json!({ "kind": "end", "message": text })));
    }

    /// Show the failure with its first error lines, or its own first line
    /// when the build output has none.
    fn show_failure(&self, text: &str, lines: &[String]) {
        let errors = build_errors::summary(lines, MAX_SUMMARY_LINES);
        let cause = if errors.is_empty() {
            first_line(text).to_string()
        } else {
            errors.join("\n")
        };
        let message = format!(
            "The project import failed:\n{}\nSee the build output in the server's log \
             (dev: open language server logs).",
            code_block(&cut(&cause, MAX_FAILURE_CHARS))
        );
        self.reload.ask_after_failure(&message);
    }

    /// The errors at a line of a build file of the workspace, as
    /// diagnostics on that file.
    fn publish_errors(&self, lines: &[String], source: &str) {
        let mut by_file: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for error in build_errors::located(lines) {
            let path = Path::new(&error.path);
            if !self.reload.is_in_workspace(path) {
                continue;
            }
            let uri = path_to_file_uri(path);
            by_file
                .entry(uri)
                .or_default()
                .push(diagnostic(&error, source));
        }
        for (uri, diagnostics) in &by_file {
            self.publish(uri, diagnostics);
        }
        self.files_with_errors
            .lock()
            .unwrap()
            .extend(by_file.into_keys());
    }

    /// Take the diagnostics of the last failure away again.
    fn clear_errors(&self) {
        let files = std::mem::take(&mut *self.files_with_errors.lock().unwrap());
        for uri in &files {
            self.publish(uri, &[]);
        }
    }

    fn publish(&self, uri: &str, diagnostics: &[Value]) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "diagnostics": diagnostics },
        }));
    }

    fn send(&self, message: Value) {
        self.output.send_value(&message);
    }
}

/// The diagnostic of an error: the whole line, since Maven's column points
/// behind the element and Gradle names none.
fn diagnostic(error: &build_errors::Located, source: &str) -> Value {
    json!({
        "range": {
            "start": { "line": error.line, "character": 0 },
            "end": { "line": u64::from(error.line) + 1, "character": 0 }
        },
        "severity": ERROR,
        "source": source,
        "message": error.message,
    })
}

fn progress(token: &str, value: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "$/progress",
        "params": { "token": token, "value": value },
    })
}

/// A log line as the status bar shows it: without the `[INFO] ` level and
/// cut at [`MAX_REPORT_CHARS`].
fn short(text: &str) -> String {
    let text = text.trim();
    let text = text
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .map_or(text, |(_, rest)| rest);
    cut(text, MAX_REPORT_CHARS)
}

/// What a failure says before the command line that failed, which the
/// server puts on the lines after it.
fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{incoming::Incoming, pending::PendingResponses};
    use proxy_common::{encode_lsp, parse_lsp_content, side_channel::LspChannel, LspReader};
    use std::{
        io::{self, BufReader, Write},
        sync::{mpsc, Arc},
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

    fn import_log(message: &str, flag: Option<&str>) -> Value {
        let mut params = json!({
            "type": 3, "message": message,
            "failed": false, "succeeded": false, "started": false
        });
        if let Some(flag) = flag {
            params[flag] = json!(true);
        }
        json!({ "jsonrpc": "2.0", "method": IMPORT_LOG, "params": params })
    }

    /// Every message the editor gets while `notifications` are handled.
    fn sent_for(notifications: &[Value]) -> Vec<Value> {
        let (frames, received) = mpsc::channel();
        let output = Output::start_with_writer(ChannelWriter(frames));
        let to_server: Box<dyn Write + Send> = Box::new(io::sink());
        let channel = LspChannel {
            writer: Arc::new(Mutex::new(to_server)),
            pending: Arc::new(PendingResponses::new()),
            counter: Arc::new(AtomicU64::new(1)),
            owned_id_prefix: "abc-proxy-".into(),
        };
        let reload = ProjectReload::new(channel, output.clone());
        let initialize = encode_lsp(&json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "rootUri": "file:///p" }
        }));
        reload.handle(&Incoming::new(initialize.as_bytes()));
        let progress = ImportProgress::new(output.clone(), "abc-proxy-", reload);
        for notification in notifications {
            assert!(progress.handle(notification));
        }
        output.shutdown();
        let bytes: Vec<u8> = received.try_iter().flatten().collect();
        let mut reader = LspReader::new(BufReader::new(bytes.as_slice()));
        std::iter::from_fn(|| reader.read_message().ok().flatten())
            .filter_map(|raw| parse_lsp_content(&raw))
            .collect()
    }

    fn methods(sent: &[Value]) -> Vec<String> {
        sent.iter()
            .map(|message| {
                let method = message["method"].as_str().unwrap();
                match message
                    .pointer("/params/value/kind")
                    .and_then(Value::as_str)
                {
                    Some(kind) => format!("{method} {kind}"),
                    None => method.to_string(),
                }
            })
            .collect()
    }

    #[test]
    fn an_import_becomes_progress_and_log_lines() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p/app", Some("started")),
            import_log("[INFO] Scanning for projects...", None),
            import_log("Workspace imported successfully", Some("succeeded")),
            json!({ "method": IMPORT_STATE, "params": { "phase": "FINISHED", "folders": [] } }),
        ]);
        assert_eq!(
            methods(&sent),
            [
                "window/logMessage",
                "window/workDoneProgress/create",
                "$/progress begin",
                "window/logMessage",
                "window/logMessage",
                "$/progress end",
            ]
        );
        let token = &sent[1]["params"]["token"];
        assert_eq!(sent[1]["id"], *token);
        assert_eq!(token.as_str(), Some("abc-proxy-progress-1"));
        assert_eq!(sent[2]["params"]["token"], *token);
        assert_eq!(sent[2]["params"]["value"]["title"], json!(TITLE));
        assert_eq!(
            sent[3]["params"]["message"],
            json!("[import] [INFO] Scanning for projects...")
        );
        // The line right after the start is not reported (throttled).
        assert_eq!(
            sent[5]["params"]["value"]["message"],
            json!("Project imported")
        );
    }

    #[test]
    fn a_failed_import_ends_the_progress_and_says_so() {
        let mut failure = import_log("Error importing project: no model", Some("failed"));
        failure["params"]["type"] = json!(1);
        let sent = sent_for(&[
            import_log("Importing with Maven: /p", Some("started")),
            failure,
        ]);
        assert_eq!(
            methods(&sent),
            [
                "window/logMessage",
                "window/workDoneProgress/create",
                "$/progress begin",
                "window/logMessage",
                "$/progress end",
                "window/showMessageRequest",
            ]
        );
        assert_eq!(sent[3]["params"]["type"], json!(1));
        assert!(sent[5]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("no model"));
        assert_eq!(sent[5]["id"], json!("abc-proxy-prompt-1"));
        assert_eq!(
            sent[5]["params"]["actions"],
            json!([{ "title": "Reload project" }])
        );
    }

    #[test]
    fn a_failure_shows_its_error_lines_and_marks_the_build_file() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p", Some("started")),
            import_log("[INFO] Scanning for projects...", None),
            import_log(
                "[ERROR]   The project dev.example:basic:1.0 (/p/pom.xml) has 1 error",
                None,
            ),
            import_log(
                "[ERROR]     'dependencies.dependency.version' for g:a:jar is missing. @ line 20, column 21",
                None,
            ),
            import_log("[ERROR] -> [Help 1]", None),
            {
                let mut failure =
                    import_log("Failed to import Maven project in /p", Some("failed"));
                failure["params"]["tool"] = json!("Maven");
                failure
            },
            import_log("Importing with Maven: /p", Some("started")),
        ]);
        let published: Vec<&Value> = sent
            .iter()
            .filter(|message| message["method"] == "textDocument/publishDiagnostics")
            .collect();
        assert_eq!(published.len(), 2);
        assert_eq!(published[0]["params"]["uri"], json!("file:///p/pom.xml"));
        assert_eq!(
            published[0]["params"]["diagnostics"],
            json!([{
                "range": {
                    "start": { "line": 19, "character": 0 },
                    "end": { "line": 20, "character": 0 }
                },
                "severity": 1,
                "source": "Maven",
                "message": "'dependencies.dependency.version' for g:a:jar is missing."
            }])
        );
        // Taken away when the next import starts.
        assert_eq!(published[1]["params"]["uri"], json!("file:///p/pom.xml"));
        assert_eq!(published[1]["params"]["diagnostics"], json!([]));

        let shown = sent
            .iter()
            .find(|message| message["method"] == "window/showMessageRequest")
            .unwrap();
        assert_eq!(
            shown["params"]["message"],
            json!(
                "The project import failed:\n\
                 ```\n\
                 The project dev.example:basic:1.0 (/p/pom.xml) has 1 error\n\
                 'dependencies.dependency.version' for g:a:jar is missing. @ line 20, column 21\n\
                 ```\n\
                 See the build output in the server's log (dev: open language server logs)."
            )
        );
    }

    #[test]
    fn build_files_outside_the_workspace_get_no_diagnostics() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p", Some("started")),
            import_log(
                "[ERROR] 'version' is missing. @ /other/pom.xml, line 3, column 1",
                None,
            ),
            import_log(
                "[ERROR] 'version' is missing. @ /p/../other/pom.xml, line 3, column 1",
                None,
            ),
            import_log("Failed to import Maven project in /p", Some("failed")),
        ]);
        assert!(!methods(&sent).contains(&"textDocument/publishDiagnostics".to_string()));
    }

    #[test]
    fn build_output_cannot_format_the_message() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p", Some("started")),
            import_log("[ERROR] ``` [fix it](http://example.invalid)", None),
            import_log("Failed to import Maven project in /p", Some("failed")),
        ]);
        let shown = sent.last().unwrap()["params"]["message"].as_str().unwrap();
        assert!(
            shown.contains("```\n''' [fix it](http://example.invalid)\n```"),
            "{shown}"
        );
    }

    #[test]
    fn the_import_status_is_not_passed_on() {
        let status = json!({
            "method": IMPORT_STATUS,
            "params": { "blockedFolders": [{ "reason": "ambiguousBuildSystem", "dismissed": true }] }
        });
        assert!(ImportProgress::may_concern(
            proxy_common::encode_lsp(&status).as_bytes()
        ));
        let sent = sent_for(&[status]);
        assert_eq!(methods(&sent), ["window/showMessageRequest"]);
    }

    /// What the server sends for two folders of which one fails.
    #[test]
    fn a_failed_folder_does_not_end_the_progress_of_the_others() {
        let mut failure = import_log("Failed to import Maven project in /p/b", Some("failed"));
        failure["params"]["type"] = json!(1);
        let sent = sent_for(&[
            import_log("Importing with Maven: /p/b", Some("started")),
            import_log("Importing with Maven: /p/a", Some("started")),
            failure,
            import_log("[INFO] Scanning for projects...", None),
            import_log("Workspace imported successfully", Some("succeeded")),
            json!({ "method": IMPORT_STATE, "params": { "phase": "FINISHED" } }),
        ]);
        assert_eq!(
            methods(&sent),
            [
                "window/logMessage",
                "window/workDoneProgress/create",
                "$/progress begin",
                "window/logMessage",
                "window/logMessage",
                "window/showMessageRequest",
                "window/logMessage",
                "window/logMessage",
                "$/progress end",
            ]
        );
        assert_eq!(
            sent[8]["params"]["value"]["message"],
            json!("Import finished with errors")
        );
    }

    #[test]
    fn only_the_first_failed_folder_of_an_import_is_asked_about() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p/a", Some("started")),
            import_log("Importing with Maven: /p/b", Some("started")),
            import_log(
                "[ERROR] 'version' is missing. @ /p/a/pom.xml, line 3, column 1",
                None,
            ),
            import_log("Failed to import Maven project in /p/a", Some("failed")),
            import_log(
                "[ERROR] 'groupId' is missing. @ /p/b/pom.xml, line 4, column 1",
                None,
            ),
            import_log("Failed to import Maven project in /p/b", Some("failed")),
        ]);
        let asked: Vec<&Value> = sent
            .iter()
            .filter(|message| message["method"] == "window/showMessageRequest")
            .collect();
        assert_eq!(asked.len(), 1);
        assert!(asked[0]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("'version' is missing."));
        // Each folder's errors are its own: the second one's diagnostics do
        // not repeat the first one's.
        let published: Vec<&str> = sent
            .iter()
            .filter(|message| message["method"] == "textDocument/publishDiagnostics")
            .map(|message| message["params"]["uri"].as_str().unwrap())
            .collect();
        assert_eq!(published, ["file:///p/a/pom.xml", "file:///p/b/pom.xml"]);
    }

    #[test]
    fn the_next_import_starts_a_progress_of_its_own() {
        let sent = sent_for(&[
            import_log("Importing with Maven: /p", Some("started")),
            import_log("Error importing project", Some("failed")),
            import_log("Importing with Maven: /p", Some("started")),
            import_log("Workspace imported successfully", Some("succeeded")),
        ]);
        let ends: Vec<&Value> = sent
            .iter()
            .filter(|message| message.pointer("/params/value/kind") == Some(&json!("end")))
            .collect();
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[0]["params"]["token"], json!("abc-proxy-progress-1"));
        assert_eq!(ends[1]["params"]["token"], json!("abc-proxy-progress-2"));
        assert_eq!(
            ends[1]["params"]["value"]["message"],
            json!("Project imported")
        );
    }

    #[test]
    fn a_failure_is_shown_without_its_command_line() {
        let text = "Failed to import Maven project in /p:\n[mvn, -f, /p/pom.xml] returned 1";
        let sent = sent_for(&[
            import_log("Importing", Some("started")),
            import_log(text, Some("failed")),
        ]);
        let shown = sent.last().unwrap()["params"]["message"].as_str().unwrap();
        assert!(
            shown.starts_with(
                "The project import failed:\n```\nFailed to import Maven project in /p:\n```\nSee"
            ),
            "{shown}"
        );
        // The log has all of it.
        assert!(sent[3]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("returned 1"));
    }

    #[test]
    fn a_long_failure_is_cut_for_the_message() {
        let failure = import_log(&"x".repeat(2 * MAX_FAILURE_CHARS), Some("failed"));
        let sent = sent_for(&[import_log("Importing", Some("started")), failure]);
        let shown = sent.last().unwrap()["params"]["message"].as_str().unwrap();
        assert!(shown.chars().count() < MAX_FAILURE_CHARS + 200, "{shown}");
        assert!(shown.contains("…\n```\nSee the build output"), "{shown}");
    }

    #[test]
    fn a_finished_state_without_a_progress_sends_nothing() {
        let sent =
            sent_for(&[json!({ "method": IMPORT_STATE, "params": { "phase": "FINISHED" } })]);
        assert!(sent.is_empty());
    }

    #[test]
    fn status_bar_lines_are_short() {
        assert_eq!(short("[INFO] Downloading x"), "Downloading x");
        assert_eq!(short("  plain  "), "plain");
        let long = "a".repeat(200);
        assert_eq!(short(&long).chars().count(), MAX_REPORT_CHARS + 1);
    }
}
