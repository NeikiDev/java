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
//!
//! The proxy turns them into standard work done progress (`$/progress`,
//! after `window/workDoneProgress/create`), which Zed shows in its status
//! bar, and passes every log line on as `window/logMessage`, so the build
//! output is readable in the server's log. A failed import is also shown as
//! a message. The progress lasts until the last folder is done: one that
//! fails does not end it for the others.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use proxy_common::contains_subslice;
use serde_json::{json, Value};

use crate::output::Output;

const IMPORT_LOG: &str = "intellij/importLog";
const IMPORT_STATE: &str = "intellij/workspaceImportState";
/// Part of the id of every progress the proxy asks the editor to create.
const CREATE_ID_MARKER: &str = "-proxy-progress-";
const TITLE: &str = "Importing project";
/// Log lines shown in the status bar at most this often; a Maven import
/// writes hundreds of them per second.
const REPORT_INTERVAL: Duration = Duration::from_millis(500);
/// Longer lines are cut for the status bar (the log keeps them whole).
const MAX_REPORT_CHARS: usize = 120;
/// The most of a failure's text shown as a message.
const MAX_FAILURE_CHARS: usize = 500;
/// LSP `MessageType.Error`.
const ERROR: u64 = 1;
/// LSP `MessageType.Info`.
const INFO: u64 = 3;

pub struct ImportProgress {
    output: Output,
    id_prefix: String,
    counter: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The token of the progress shown now.
    token: Option<String>,
    last_report: Option<Instant>,
    /// The folders that started importing and have not failed.
    importing: usize,
    has_failure: bool,
}

impl ImportProgress {
    /// `owned_id_prefix` is the start of every request id the proxy owns
    /// (`<proxy id>-proxy-`).
    pub fn new(output: Output, owned_id_prefix: &str) -> Self {
        Self {
            output,
            id_prefix: format!("{owned_id_prefix}progress-"),
            counter: AtomicU64::new(1),
            state: Mutex::new(State::default()),
        }
    }

    /// Whether a raw server message may be one this module handles.
    pub fn may_concern(raw: &[u8]) -> bool {
        contains_subslice(raw, IMPORT_LOG.as_bytes())
            || contains_subslice(raw, IMPORT_STATE.as_bytes())
    }

    /// Handle a server notification; returns whether it was one of the
    /// import's, which the editor then does not get as it is.
    pub fn handle(&self, message: &Value) -> bool {
        let params = &message["params"];
        match message.get("method").and_then(Value::as_str) {
            Some(IMPORT_LOG) => self.log_line(params),
            Some(IMPORT_STATE) => self.state_changed(params),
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
        } else if flag("succeeded") {
            self.end();
        } else if flag("failed") {
            self.folder_failed(text);
        } else {
            self.report(text);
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
    /// folder.
    fn folder_failed(&self, text: &str) {
        let is_last = {
            let mut state = self.state.lock().unwrap();
            state.has_failure = true;
            state.importing = state.importing.saturating_sub(1);
            state.importing == 0
        };
        if is_last {
            self.end();
        }
        self.show_failure(text);
    }

    /// End the progress shown, if any: the whole workspace is done.
    fn end(&self) {
        let ended = std::mem::take(&mut *self.state.lock().unwrap());
        let Some(token) = ended.token else {
            return;
        };
        let text = if ended.has_failure {
            "Import finished with errors"
        } else {
            "Project imported"
        };
        self.send(progress(&token, json!({ "kind": "end", "message": text })));
    }

    fn show_failure(&self, text: &str) {
        let message = format!(
            "The project import failed: {}\nSee the build output in the server's log \
             (dev: open language server logs).",
            cut(first_line(text), MAX_FAILURE_CHARS)
        );
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": ERROR, "message": message },
        }));
    }

    fn send(&self, message: Value) {
        self.output.send_value(&message);
    }
}

/// Whether a raw editor message answers a `window/workDoneProgress/create`
/// request of the proxy, which the server must not see.
pub fn is_create_response(raw: &[u8]) -> bool {
    contains_subslice(raw, CREATE_ID_MARKER.as_bytes())
        && proxy_common::parse_lsp_content(raw).is_some_and(|message| {
            message.get("method").is_none()
                && message["id"]
                    .as_str()
                    .is_some_and(|id| id.contains(CREATE_ID_MARKER))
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

/// `text`, with `…` in place of what comes after `max` characters.
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};
    use std::{
        io::{self, BufReader, Write},
        sync::mpsc,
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
        let progress = ImportProgress::new(output.clone(), "abc-proxy-");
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
                "window/showMessage",
            ]
        );
        assert_eq!(sent[3]["params"]["type"], json!(1));
        assert!(sent[5]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("no model"));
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
                "window/showMessage",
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
                "The project import failed: Failed to import Maven project in /p:\nSee"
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
        assert!(shown.contains("…\nSee the build output"), "{shown}");
    }

    #[test]
    fn a_finished_state_without_a_progress_sends_nothing() {
        let sent =
            sent_for(&[json!({ "method": IMPORT_STATE, "params": { "phase": "FINISHED" } })]);
        assert!(sent.is_empty());
    }

    #[test]
    fn only_answers_to_its_own_requests_are_held_back() {
        let own = json!({ "jsonrpc": "2.0", "id": "abc-proxy-progress-1", "result": null });
        assert!(is_create_response(encode_lsp(&own).as_bytes()));
        let request =
            json!({ "jsonrpc": "2.0", "id": 4, "method": "x", "params": "-proxy-progress-" });
        assert!(!is_create_response(encode_lsp(&request).as_bytes()));
        let other = json!({ "jsonrpc": "2.0", "id": 4, "result": null });
        assert!(!is_create_response(encode_lsp(&other).as_bytes()));
    }

    #[test]
    fn status_bar_lines_are_short() {
        assert_eq!(short("[INFO] Downloading x"), "Downloading x");
        assert_eq!(short("  plain  "), "plain");
        let long = "a".repeat(200);
        assert_eq!(short(&long).chars().count(), MAX_REPORT_CHARS + 1);
    }
}
