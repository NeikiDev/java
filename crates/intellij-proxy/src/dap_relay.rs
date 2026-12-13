//! DAP relay for the IntelliJ server's debugger.
//!
//! `start_debug_server` returns a port where intellij-server speaks the Debug
//! Adapter Protocol. Its `Source.path` values are URIs
//! (`file:///…/App.java`, `jar:///…/src.zip!/…/String.java`), which VS Code
//! tolerates but Zed does not: Zed needs an absolute file path to show the
//! current line, and without a usable frame it never asks for scopes or
//! variables. The proxy therefore answers `start_debug_server` with the port
//! of this relay, which forwards the session and rewrites source paths:
//!
//! - adapter → editor: `file://` URIs become paths; `jar:` library URIs are
//!   extracted through [`library_sources`] and become the cached file's path;
//! - editor → adapter: paths inside the library cache become their `jar:` URI
//!   again (e.g. breakpoints set in an extracted library source).
//!
//! It also links the stack frames in `output` events to their files (see
//! [`stack_trace_links`]) and colors the text of those events (see
//! [`console_colors`]), which Zed would otherwise draw in the muted text
//! color, and renames the placeholder thread the server lists while the
//! program runs (see [`rename_placeholder_thread`]). Lines typed into the
//! debug console while the program runs go to its `System.in` (see
//! [`process_input`]). Other messages without a `source` are forwarded byte
//! for byte.

use std::{
    io::{self, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

use proxy_common::{
    contains_subslice, encode_lsp, file_uri_to_path, is_dap_frame, parse_lsp_content, LspReader,
};
use serde_json::Value;

use crate::{
    console_colors, json_walk, library_sources, lsp_info, lsp_warn, process_input::ProcessInput,
    stack_trace_links::StackTraceLinks, tcp,
};

/// How long the relay waits for the editor to connect, first and again after
/// the last session ended (Zed restarts a session by reconnecting).
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// The name of the one thread the server lists while no thread is suspended.
const PLACEHOLDER_THREAD: &str = "dummy thread";

/// What Zed's thread picker shows for that placeholder instead. It names no
/// state: Zed keeps showing the last list after the session ended, so a name
/// like "Running" would stay after the program and the debugger stopped.
/// Pausing this entry pauses all threads.
const PLACEHOLDER_THREAD_LABEL: &str = "All threads";

/// Start a relay to the debug adapter on `adapter_port`; returns the port the
/// editor should connect to.
///
/// The first connection goes to `adapter_port`. Zed restarts a session by
/// reconnecting to the same (relay) port, so the relay keeps listening and
/// gets a fresh adapter from `reopen` (a new `start_debug_server`) for every
/// later connection, as the VS Code client does per session.
pub fn start(
    adapter_port: u16,
    reopen: impl FnMut() -> io::Result<u16> + Send + 'static,
    links: Option<StackTraceLinks>,
) -> io::Result<u16> {
    let listener = tcp::bind_loopback()?;
    let port = listener.local_addr()?.port();
    thread::Builder::new()
        .name("intellij-dap-relay".into())
        .spawn(move || {
            let links = links.map(Arc::new);
            let relay = serve(
                listener,
                adapter_port,
                reopen,
                ACCEPT_TIMEOUT,
                &ACTIVE,
                links,
            );
            if let Err(error) = relay {
                lsp_warn!("IntelliJ debug relay ended: {error}");
            }
        })?;
    Ok(port)
}

fn serve(
    listener: TcpListener,
    adapter_port: u16,
    mut reopen: impl FnMut() -> io::Result<u16>,
    idle_timeout: Duration,
    registry: &'static Registry,
    links: Option<Arc<StackTraceLinks>>,
) -> io::Result<()> {
    let sessions = Arc::new(Sessions::new());
    let keep_listening = || sessions.keep_listening(idle_timeout);
    let Some(first) = tcp::accept_while(&listener, keep_listening)? else {
        return Ok(());
    };
    spawn_session(first, adapter_port, &sessions, registry, &links)?;
    while let Some(editor) = tcp::accept_while(&listener, keep_listening)? {
        match reopen() {
            Ok(port) => spawn_session(editor, port, &sessions, registry, &links)?,
            Err(error) => {
                lsp_warn!("IntelliJ debug relay cannot restart the session: {error}");
                let _ = editor.shutdown(Shutdown::Both);
            }
        }
    }
    Ok(())
}

/// Running relay sessions. The relay keeps listening for restarts while one
/// runs, and for [`ACCEPT_TIMEOUT`] after the last one ended.
struct Sessions {
    active: AtomicUsize,
    idle_since: Mutex<Instant>,
}

impl Sessions {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            idle_since: Mutex::new(Instant::now()),
        }
    }

    fn keep_listening(&self, idle_timeout: Duration) -> bool {
        self.active.load(Ordering::Acquire) > 0
            || self.idle_since.lock().unwrap().elapsed() < idle_timeout
    }

    fn begin(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }

    fn end(&self) {
        *self.idle_since.lock().unwrap() = Instant::now();
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_session(
    editor: TcpStream,
    adapter_port: u16,
    sessions: &Arc<Sessions>,
    registry: &'static Registry,
    links: &Option<Arc<StackTraceLinks>>,
) -> io::Result<()> {
    let sessions = Arc::clone(sessions);
    let links = links.clone();
    sessions.begin();
    let spawned = thread::Builder::new()
        .name("intellij-dap-session".into())
        .spawn({
            let sessions = Arc::clone(&sessions);
            move || {
                if let Err(error) = relay_session(editor, adapter_port, registry, links) {
                    lsp_warn!("IntelliJ debug session relay ended: {error}");
                }
                sessions.end();
            }
        });
    if spawned.is_err() {
        sessions.end();
    }
    spawned.map(|_| ())
}

fn relay_session(
    editor: TcpStream,
    adapter_port: u16,
    registry: &'static Registry,
    links: Option<Arc<StackTraceLinks>>,
) -> io::Result<()> {
    editor.set_nonblocking(false)?;
    let adapter = TcpStream::connect(("localhost", adapter_port))?;
    let session = Arc::new(Session::new(adapter.try_clone()?));
    let _registered = Registered::new(registry, &session);
    tcp::relay(
        &editor,
        &adapter,
        || {
            let result = pump_to_adapter(&editor, &session);
            // The editor went away without ending the session (Zed quit or
            // crashed): end the debuggee as a disconnect would, or it keeps
            // running (and holding its ports) after the editor is gone.
            session.end_debuggee(DISCONNECT_TIMEOUT);
            result
        },
        || pump_to_editor(&adapter, &editor, &session, links.as_deref()),
    )
}

/// How long ending a session waits for the adapter to answer `disconnect`.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// `seq` of the `disconnect` the relay sends on its own; its response is not
/// forwarded to the editor. Below `i32::MAX`, since JVM adapters may read
/// `seq` as an `int`.
const RELAY_DISCONNECT_SEQ: i64 = 2_000_000_000;

/// One relayed debug session, as far as ending it is concerned.
struct Session {
    /// The adapter connection; every write to it goes through this lock so
    /// the relay's own `disconnect` never interleaves with a forwarded frame.
    adapter: Mutex<TcpStream>,
    state: Mutex<SessionState>,
    changed: Condvar,
    /// Console lines for the program's `System.in`.
    input: Mutex<ProcessInput>,
}

#[derive(Default)]
struct SessionState {
    /// The editor attached to a running JVM, which must survive the session.
    attached: bool,
    /// A `disconnect` went to the adapter (from the editor or the relay).
    disconnect_sent: bool,
    /// The adapter answered a `disconnect`, or closed the connection.
    ended: bool,
}

impl Session {
    fn new(adapter: TcpStream) -> Self {
        Self {
            adapter: Mutex::new(adapter),
            state: Mutex::new(SessionState::default()),
            changed: Condvar::new(),
            input: Mutex::new(ProcessInput::default()),
        }
    }

    fn write_to_adapter(&self, raw: &[u8]) -> io::Result<()> {
        let mut adapter = self.adapter.lock().unwrap();
        adapter.write_all(raw)?;
        adapter.flush()
    }

    /// Note a request the editor sends to the adapter.
    fn editor_request(&self, raw: &[u8]) {
        let command = request_command(raw);
        let mut state = self.state.lock().unwrap();
        match command.as_deref() {
            Some("attach") => state.attached = true,
            Some("disconnect") => state.disconnect_sent = true,
            _ => {}
        }
    }

    fn mark_ended(&self) {
        self.state.lock().unwrap().ended = true;
        self.changed.notify_all();
    }

    /// Unless a `disconnect` already went out, send one that terminates a
    /// launched debuggee (and only detaches from an attached JVM). Then wait
    /// up to `timeout` for the adapter to answer.
    fn end_debuggee(&self, timeout: Duration) {
        let send = {
            let mut state = self.state.lock().unwrap();
            if state.ended {
                return;
            }
            let already_sent = std::mem::replace(&mut state.disconnect_sent, true);
            (!already_sent).then_some(!state.attached)
        };
        if let Some(terminate_debuggee) = send {
            let disconnect = disconnect_request(terminate_debuggee);
            if let Err(error) = self.write_to_adapter(disconnect.as_bytes()) {
                lsp_warn!("IntelliJ debug relay cannot end the debuggee: {error}");
                self.mark_ended();
                return;
            }
        }
        let state = self.state.lock().unwrap();
        let (state, wait) = self
            .changed
            .wait_timeout_while(state, timeout, |state| !state.ended)
            .unwrap();
        drop(state);
        if wait.timed_out() {
            lsp_warn!("IntelliJ debugger did not answer `disconnect` in time");
        }
    }
}

fn disconnect_request(terminate_debuggee: bool) -> String {
    encode_lsp(&serde_json::json!({
        "seq": RELAY_DISCONNECT_SEQ,
        "type": "request",
        "command": "disconnect",
        "arguments": { "restart": false, "terminateDebuggee": terminate_debuggee },
    }))
}

/// The `command` of a DAP request; only frames that can hold one of the
/// commands the relay watches are parsed.
fn request_command(raw: &[u8]) -> Option<String> {
    if !contains_subslice(raw, b"\"disconnect\"") && !contains_subslice(raw, b"\"attach\"") {
        return None;
    }
    let message = parse_lsp_content(raw)?;
    if message["type"] != "request" {
        return None;
    }
    message["command"].as_str().map(str::to_string)
}

/// Whether a frame from the adapter answers a `disconnect`: `Some(true)` if
/// it answers the relay's own one.
fn disconnect_response(raw: &[u8]) -> Option<bool> {
    if !contains_subslice(raw, b"\"disconnect\"") {
        return None;
    }
    let message = parse_lsp_content(raw)?;
    (message["type"] == "response" && message["command"] == "disconnect")
        .then(|| message["request_seq"] == RELAY_DISCONNECT_SEQ)
}

/// Running sessions, so they can be ended when the proxy shuts down.
type Registry = Mutex<Vec<Weak<Session>>>;

/// The sessions running in this proxy.
static ACTIVE: Registry = Mutex::new(Vec::new());

/// Keeps a session in its registry while it runs.
struct Registered {
    registry: &'static Registry,
    session: Weak<Session>,
}

impl Registered {
    fn new(registry: &'static Registry, session: &Arc<Session>) -> Self {
        let session = Arc::downgrade(session);
        registry.lock().unwrap().push(session.clone());
        Self { registry, session }
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap()
            .retain(|session| !session.ptr_eq(&self.session) && session.strong_count() > 0);
    }
}

/// End every running debug session as a `disconnect` would, waiting no
/// longer than `timeout` in all. Called before the IntelliJ server stops: its debugger
/// stops with it, while the programs it launched would keep running.
pub fn end_all_sessions(timeout: Duration) {
    end_sessions(&ACTIVE, timeout);
}

fn end_sessions(registry: &Registry, timeout: Duration) {
    let sessions: Vec<Arc<Session>> = registry
        .lock()
        .unwrap()
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    if sessions.is_empty() {
        return;
    }
    lsp_info!("Ending {} IntelliJ debug session(s)", sessions.len());
    let deadline = Instant::now() + timeout;
    let (done, ended) = mpsc::channel();
    for session in &sessions {
        let (session, done) = (Arc::clone(session), done.clone());
        thread::spawn(move || {
            session.end_debuggee(deadline.saturating_duration_since(Instant::now()));
            let _ = done.send(());
        });
    }
    // The threads are not joined: one can block past the deadline, in a
    // write to an adapter that stopped reading.
    for _ in &sessions {
        let left = deadline.saturating_duration_since(Instant::now());
        if ended.recv_timeout(left).is_err() {
            lsp_warn!("IntelliJ debug sessions did not end in time");
            return;
        }
    }
}

#[derive(Clone, Copy)]
enum Direction {
    ToAdapter,
    ToEditor,
}

fn pump_to_adapter(editor: &TcpStream, session: &Session) -> io::Result<()> {
    let mut reader = LspReader::new(io::BufReader::new(editor));
    while let Some(raw) = reader.read_message()? {
        if !is_dap_frame(&raw) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a DAP message",
            ));
        }
        session.editor_request(&raw);
        let raw = session.input.lock().unwrap().route_to_adapter(raw);
        let out = rewrite_message(raw, Direction::ToAdapter, None);
        session.write_to_adapter(&out)?;
    }
    Ok(())
}

/// Forward the adapter's messages until it closes the connection. Once the
/// editor is gone they are only read, so the adapter can still answer the
/// `disconnect` that ends its debuggee.
fn pump_to_editor(
    adapter: &TcpStream,
    mut editor: &TcpStream,
    session: &Session,
    links: Option<&StackTraceLinks>,
) -> io::Result<()> {
    let mut reader = LspReader::new(io::BufReader::new(adapter));
    let mut editor_open = true;
    let result = loop {
        let raw = match reader.read_message() {
            Ok(Some(raw)) => raw,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        let answered = disconnect_response(&raw);
        if answered.is_some() {
            session.mark_ended();
        }
        if !editor_open || answered == Some(true) {
            continue;
        }
        let raw = session.input.lock().unwrap().route_to_editor(raw);
        let out = rewrite_message(raw, Direction::ToEditor, links);
        if editor
            .write_all(&out)
            .and_then(|()| editor.flush())
            .is_err()
        {
            editor_open = false;
        }
    };
    session.mark_ended();
    result
}

/// Rewrites a `Source.path`, given the library cache root.
type PathRewrite = fn(&str, Option<&Path>) -> Option<String>;

fn rewrite_message(raw: Vec<u8>, direction: Direction, links: Option<&StackTraceLinks>) -> Vec<u8> {
    let (marker, rewrite): (&[u8], PathRewrite) = match direction {
        Direction::ToEditor => (b"\"source", editor_path),
        Direction::ToAdapter => (
            proxy_common::contract::LIBRARY_SOURCES_DIR.as_bytes(),
            adapter_path,
        ),
    };
    let has_sources = contains_subslice(&raw, marker);
    let to_editor = matches!(direction, Direction::ToEditor);
    let may_be_output = to_editor && contains_subslice(&raw, b"\"output\"");
    let may_be_placeholder = to_editor && contains_subslice(&raw, PLACEHOLDER_THREAD.as_bytes());
    if !has_sources && !may_be_output && !may_be_placeholder {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    let mut changed = false;
    if may_be_output && is_output_event(&message) {
        if let Some(links) = links {
            changed |= link_stack_frames(&mut message, links);
        }
        changed |= colorize_output(&mut message);
    }
    if may_be_placeholder {
        changed |= rename_placeholder_thread(&mut message);
    }
    if has_sources {
        let root = library_sources::cache_root();
        changed |= rewrite_sources(&mut message, &mut |path| rewrite(path, root));
    }
    if changed {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    }
}

fn is_output_event(message: &Value) -> bool {
    message["type"] == "event" && message["event"] == "output"
}

/// While the program runs, the server answers `threads` with a single
/// placeholder named `dummy thread` (the protocol asks for at least one
/// thread). Zed shows that name in its thread picker, so give it a readable
/// one that stays true once the session ended. The id stays, so requests
/// for it (such as `pause`) work as before.
fn rename_placeholder_thread(message: &mut Value) -> bool {
    if message["type"] != "response" || message["command"] != "threads" {
        return false;
    }
    let Some(Value::Array(threads)) = message
        .get_mut("body")
        .and_then(|body| body.get_mut("threads"))
    else {
        return false;
    };
    let mut changed = false;
    for thread in threads {
        if thread["name"] == PLACEHOLDER_THREAD {
            thread["name"] = Value::from(PLACEHOLDER_THREAD_LABEL);
            changed = true;
        }
    }
    changed
}

/// Link the stack frames of an `output` event (see [`stack_trace_links`]).
fn link_stack_frames(message: &mut Value, links: &StackTraceLinks) -> bool {
    let body = &mut message["body"];
    if body["category"] == "telemetry" {
        return false;
    }
    let Some(Value::String(output)) = body.get_mut("output") else {
        return false;
    };
    match links.link(output) {
        Some(linked) => {
            *output = linked;
            true
        }
        None => false,
    }
}

/// Give the text of an `output` event a readable color (see [`console_colors`]).
fn colorize_output(message: &mut Value) -> bool {
    let body = &mut message["body"];
    let category = body["category"].as_str().map(str::to_owned);
    let Some(Value::String(output)) = body.get_mut("output") else {
        return false;
    };
    match console_colors::colorize(output, category.as_deref()) {
        Some(colored) => {
            *output = colored;
            true
        }
        None => false,
    }
}

/// Apply `rewrite` to the `path` of every DAP `Source` object: values under
/// a `source` key and elements of a `sources` array.
fn rewrite_sources(value: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match (key.as_str(), &mut *child) {
                    ("source", Value::Object(_)) => changed |= rewrite_path(child, rewrite),
                    ("sources", Value::Array(sources)) => {
                        for source in sources.iter_mut() {
                            changed |= rewrite_path(source, rewrite);
                        }
                    }
                    _ => {}
                }
                changed |= rewrite_sources(child, rewrite);
            }
        }
        Value::Array(values) => {
            for value in values {
                changed |= rewrite_sources(value, rewrite);
            }
        }
        _ => {}
    }
    changed
}

fn rewrite_path(source: &mut Value, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match source.get_mut("path") {
        Some(Value::String(path)) => json_walk::replace_string(path, rewrite),
        _ => false,
    }
}

/// Adapter → editor: a URI becomes an absolute file path.
fn editor_path(path: &str, root: Option<&Path>) -> Option<String> {
    let file_uri = if path.starts_with("file://") {
        path.to_string()
    } else if path.starts_with("jar:") {
        library_sources::materialize_uri(path, root?)?
    } else {
        return None;
    };
    file_uri_to_path(&file_uri).map(|path| path.to_string_lossy().into_owned())
}

/// Editor → adapter: an extracted library file becomes its `jar:` URI.
fn adapter_path(path: &str, root: Option<&Path>) -> Option<String> {
    library_sources::jar_uri_for_cached(Path::new(path), root?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rewrite_to_editor(mut message: Value) -> Value {
        rewrite_sources(&mut message, &mut |path| editor_path(path, None));
        message
    }

    #[test]
    fn file_uris_in_stack_frames_become_paths() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "stackTrace",
            "body": { "stackFrames": [
                { "id": 7, "name": "main", "line": 7, "column": 1,
                  "source": { "name": "App.java", "path": "file:///Users/me/p/src/App%20One.java" } },
                { "id": 8, "name": "run", "line": 1, "column": 1,
                  "source": { "name": "Native.java", "sourceReference": 3 } }
            ]}
        }));
        assert_eq!(
            message["body"]["stackFrames"][0]["source"]["path"],
            json!("/Users/me/p/src/App One.java")
        );
        assert_eq!(
            message["body"]["stackFrames"][1]["source"].get("path"),
            None
        );
    }

    #[test]
    fn loaded_sources_and_breakpoint_events_are_rewritten() {
        let message = rewrite_to_editor(json!({
            "type": "response", "command": "loadedSources",
            "body": { "sources": [{ "name": "A.java", "path": "file:///p/A.java" }] }
        }));
        assert_eq!(message["body"]["sources"][0]["path"], json!("/p/A.java"));

        let message = rewrite_to_editor(json!({
            "type": "event", "event": "breakpoint",
            "body": { "breakpoint": { "verified": true, "source": { "path": "file:///p/B.java" } } }
        }));
        assert_eq!(
            message["body"]["breakpoint"]["source"]["path"],
            json!("/p/B.java")
        );
    }

    #[test]
    fn output_events_are_colored() {
        let raw = encode_lsp(&json!({
            "type": "event", "event": "output",
            "body": { "category": "stderr", "output": "boom\n" }
        }))
        .into_bytes();
        let message = parse_lsp_content(&rewrite_message(raw, Direction::ToEditor, None)).unwrap();
        assert_eq!(message["body"]["output"], json!("\u{1b}[31mboom\n"));

        // Requests to the adapter that mention `"output"` stay as they are.
        let raw = encode_lsp(&json!({
            "type": "request", "command": "evaluate", "arguments": { "expression": "\"output\"" }
        }))
        .into_bytes();
        assert_eq!(
            rewrite_message(raw.clone(), Direction::ToAdapter, None),
            raw
        );
    }

    #[test]
    fn the_placeholder_thread_gets_a_readable_name() {
        let threads = |names: &[&str]| {
            encode_lsp(&json!({
                "type": "response", "command": "threads", "success": true,
                "body": { "threads": names.iter().enumerate()
                    .map(|(id, name)| json!({ "id": id + 1, "name": name }))
                    .collect::<Vec<_>>() }
            }))
            .into_bytes()
        };
        let message = parse_lsp_content(&rewrite_message(
            threads(&["dummy thread"]),
            Direction::ToEditor,
            None,
        ))
        .unwrap();
        assert_eq!(
            message["body"]["threads"],
            json!([{ "id": 1, "name": "All threads" }])
        );

        // Real threads, and other messages that mention the name, stay as they are.
        let raw = threads(&["\"main\"@1 in group \"main\": RUNNING"]);
        assert_eq!(rewrite_message(raw.clone(), Direction::ToEditor, None), raw);
        let raw = encode_lsp(&json!({
            "type": "response", "command": "evaluate", "success": true,
            "body": { "result": "dummy thread" }
        }))
        .into_bytes();
        assert_eq!(rewrite_message(raw.clone(), Direction::ToEditor, None), raw);
    }

    #[cfg(not(windows))]
    #[test]
    fn stack_frames_in_output_events_are_linked_and_colored() {
        let links = StackTraceLinks::new(Box::new(|lines| {
            Some(vec![json!([{ "uri": "file:///p/App.java" }]); lines.len()])
        }));
        let raw = encode_lsp(&json!({
            "type": "event", "event": "output",
            "body": { "category": "stderr", "output": "\tat dev.App.main(App.java:3)\n" }
        }))
        .into_bytes();
        let message =
            parse_lsp_content(&rewrite_message(raw, Direction::ToEditor, Some(&links))).unwrap();
        assert_eq!(
            message["body"]["output"],
            json!("\u{1b}[31m\tat dev.App.main(App.java:3) \u{1b}[90mzed://file/p/App.java:3\u{1b}[0m\u{1b}[31m\n")
        );
    }

    #[test]
    fn plain_paths_and_other_strings_are_untouched() {
        let original = json!({
            "type": "event", "event": "output",
            "body": { "output": "see file:///p/A.java", "source": { "path": "/p/A.java" } }
        });
        assert_eq!(rewrite_to_editor(original.clone()), original);
    }

    #[test]
    fn relays_a_session_end_to_end() {
        use std::io::BufReader;

        let adapter = TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter_port = adapter.local_addr().unwrap().port();
        let fake_adapter = thread::spawn(move || {
            let (stream, _) = adapter.accept().unwrap();
            let mut reader = LspReader::new(BufReader::new(&stream));
            let request = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
            assert_eq!(request["command"], json!("stackTrace"));
            let response = json!({
                "type": "response", "request_seq": request["seq"], "command": "stackTrace",
                "body": { "stackFrames": [{ "id": 1, "line": 3, "column": 1,
                    "source": { "path": "file:///p/App.java" } }] }
            });
            (&stream)
                .write_all(encode_lsp(&response).as_bytes())
                .unwrap();
        });

        let relay_port = start(adapter_port, || Err(io::Error::other("no restart")), None).unwrap();
        let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        let request = json!({ "seq": 1, "type": "request", "command": "stackTrace" });
        (&editor)
            .write_all(encode_lsp(&request).as_bytes())
            .unwrap();
        let mut reader = LspReader::new(BufReader::new(&editor));
        let response = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(
            response["body"]["stackFrames"][0]["source"]["path"],
            json!("/p/App.java")
        );
        fake_adapter.join().unwrap();
    }

    #[test]
    fn reconnects_get_a_fresh_adapter() {
        use std::sync::mpsc;

        // Each fake adapter accepts one session and reports it.
        let (sessions, received) = mpsc::channel();
        let fake_adapter = move |label: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let sessions = sessions.clone();
            thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                sessions.send(label).unwrap();
                let _ = stream.shutdown(Shutdown::Both);
            });
            port
        };
        let first = fake_adapter("first");
        let mut second = Some(fake_adapter("second"));
        let relay_port = start(
            first,
            move || second.take().ok_or(io::Error::other("once")),
            None,
        )
        .unwrap();

        for expected in ["first", "second"] {
            let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
            assert_eq!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                expected
            );
            drop(editor);
        }
    }

    #[test]
    fn stops_listening_once_idle() {
        let adapter = TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter_port = adapter.local_addr().unwrap().port();
        let fake_adapter = thread::spawn(move || {
            let (stream, _) = adapter.accept().unwrap();
            let _ = stream.shutdown(Shutdown::Both);
        });
        let listener = tcp::bind_loopback().unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        let relay = thread::spawn(move || {
            serve(
                listener,
                adapter_port,
                || Err(io::Error::other("no restart")),
                Duration::from_millis(200),
                &ACTIVE,
                None,
            )
        });

        let editor = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        fake_adapter.join().unwrap();
        drop(editor);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !relay.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(relay.is_finished(), "relay kept listening after going idle");
        relay.join().unwrap().unwrap();
        assert!(TcpStream::connect(("127.0.0.1", relay_port)).is_err());
    }

    /// A fake adapter that reads requests until a `disconnect`, answers it
    /// and closes; reports the commands it saw and the disconnect arguments.
    fn disconnect_recording_adapter() -> (u16, thread::JoinHandle<(Vec<String>, Value)>) {
        use std::io::BufReader;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let adapter = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            let mut reader = LspReader::new(BufReader::new(&stream));
            let mut commands = Vec::new();
            loop {
                let request = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
                let command = request["command"].as_str().unwrap().to_string();
                commands.push(command.clone());
                let response = json!({
                    "type": "response", "request_seq": request["seq"],
                    "command": command, "success": true
                });
                (&stream)
                    .write_all(encode_lsp(&response).as_bytes())
                    .unwrap();
                if command == "disconnect" {
                    let _ = stream.shutdown(Shutdown::Both);
                    return (commands, request["arguments"].clone());
                }
            }
        });
        (port, adapter)
    }

    fn registry() -> &'static Registry {
        Box::leak(Box::new(Mutex::new(Vec::new())))
    }

    fn start_relay(adapter_port: u16, registry: &'static Registry) -> u16 {
        let listener = tcp::bind_loopback().unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            serve(
                listener,
                adapter_port,
                || Err(io::Error::other("no restart")),
                Duration::from_secs(1),
                registry,
                None,
            )
        });
        port
    }

    fn send(editor: &TcpStream, seq: u64, command: &str) {
        let request = json!({ "seq": seq, "type": "request", "command": command, "arguments": {} });
        let mut editor = editor;
        editor.write_all(encode_lsp(&request).as_bytes()).unwrap();
    }

    /// Read the editor side until the response to `command`.
    fn await_response(reader: &mut LspReader<io::BufReader<&TcpStream>>, command: &str) {
        loop {
            let message = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
            if message["command"] == command {
                return;
            }
        }
    }

    fn connect_editor(port: u16) -> TcpStream {
        let editor = TcpStream::connect(("127.0.0.1", port)).unwrap();
        editor
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        editor
    }

    #[test]
    fn a_vanished_editor_terminates_the_launched_debuggee() {
        let (adapter_port, adapter) = disconnect_recording_adapter();
        let editor = connect_editor(start_relay(adapter_port, registry()));
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        send(&editor, 1, "launch");
        await_response(&mut reader, "launch");
        drop(reader);
        drop(editor);

        let (commands, arguments) = adapter.join().unwrap();
        assert_eq!(commands, ["launch", "disconnect"]);
        assert_eq!(arguments["terminateDebuggee"], json!(true));
    }

    #[test]
    fn a_vanished_editor_only_detaches_from_an_attached_jvm() {
        let (adapter_port, adapter) = disconnect_recording_adapter();
        let editor = connect_editor(start_relay(adapter_port, registry()));
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        send(&editor, 1, "attach");
        await_response(&mut reader, "attach");
        drop(reader);
        drop(editor);

        let (commands, arguments) = adapter.join().unwrap();
        assert_eq!(commands, ["attach", "disconnect"]);
        assert_eq!(arguments["terminateDebuggee"], json!(false));
    }

    #[test]
    fn an_editor_disconnect_is_not_repeated() {
        let (adapter_port, adapter) = disconnect_recording_adapter();
        let editor = connect_editor(start_relay(adapter_port, registry()));
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        send(&editor, 1, "launch");
        send(&editor, 2, "disconnect");
        await_response(&mut reader, "disconnect");

        let (commands, arguments) = adapter.join().unwrap();
        assert_eq!(commands, ["launch", "disconnect"]);
        // The editor's own arguments, not the relay's.
        assert_eq!(arguments, json!({}));
    }

    #[test]
    fn shutting_down_ends_running_sessions_without_telling_the_editor() {
        let (adapter_port, adapter) = disconnect_recording_adapter();
        let registry = registry();
        let editor = connect_editor(start_relay(adapter_port, registry));
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        send(&editor, 1, "launch");
        await_response(&mut reader, "launch");

        end_sessions(registry, Duration::from_secs(5));
        let (commands, arguments) = adapter.join().unwrap();
        assert_eq!(commands, ["launch", "disconnect"]);
        assert_eq!(arguments["terminateDebuggee"], json!(true));
        // The relay's own disconnect response stays with the relay: the
        // editor only sees its session close.
        assert!(reader.read_message().unwrap().is_none());
        // The session leaves the registry once its relay thread is done.
        let deadline = Instant::now() + Duration::from_secs(5);
        let running = || {
            registry
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.strong_count() > 0)
        };
        while running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!running(), "the ended session stayed registered");
    }

    #[test]
    fn shutting_down_does_not_wait_for_an_adapter_that_stopped_reading() {
        // An adapter that accepts the connection and then never reads.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter_port = listener.local_addr().unwrap().port();
        let (stalled_tx, stalled_rx) = mpsc::channel();
        thread::spawn(move || stalled_tx.send(listener.accept().unwrap().0));
        let registry = registry();
        let editor = connect_editor(start_relay(adapter_port, registry));
        let _stalled = stalled_rx.recv_timeout(Duration::from_secs(15)).unwrap();

        // Fill the connection until the relay's write to the adapter blocks
        // (while it holds the adapter lock).
        editor
            .set_write_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let request = json!({
            "seq": 1, "type": "request", "command": "evaluate",
            "arguments": { "expression": "x".repeat(64 * 1024) }
        });
        let frame = encode_lsp(&request);
        while (&editor).write_all(frame.as_bytes()).is_ok() {}

        let started = Instant::now();
        end_sessions(registry, Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "ending sessions waited for a stalled adapter"
        );
    }

    /// A fake adapter for one session: it reports a stopped thread first if
    /// asked to, then answers the first request and reports it.
    fn input_adapter(stopped: bool) -> (u16, mpsc::Receiver<Value>) {
        use std::io::BufReader;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requests, received) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            if stopped {
                let event = json!({ "seq": 1, "type": "event", "event": "stopped",
                    "body": { "reason": "breakpoint", "threadId": 1, "allThreadsStopped": true } });
                (&stream).write_all(encode_lsp(&event).as_bytes()).unwrap();
            }
            let mut reader = LspReader::new(BufReader::new(&stream));
            let request = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
            let response = json!({
                "seq": 2, "type": "response", "request_seq": request["seq"],
                "command": request["command"], "success": true,
                "body": { "result": "4", "variablesReference": 0 }
            });
            (&stream)
                .write_all(encode_lsp(&response).as_bytes())
                .unwrap();
            requests.send(request).unwrap();
            let _ = reader.read_message();
        });
        (port, received)
    }

    fn read_message(reader: &mut LspReader<io::BufReader<&TcpStream>>) -> Value {
        parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap()
    }

    #[test]
    fn console_lines_go_to_the_program_only_while_it_runs() {
        let (first, first_requests) = input_adapter(true);
        let (second, second_requests) = input_adapter(false);
        let mut second = Some(second);
        let relay_port = start(
            first,
            move || second.take().ok_or(io::Error::other("once")),
            None,
        )
        .unwrap();
        let repl = json!({ "seq": 5, "type": "request", "command": "evaluate",
            "arguments": { "expression": "Ada", "context": "repl", "frameId": 1 } });

        // Stopped at a breakpoint: the debugger evaluates the line.
        let editor = connect_editor(relay_port);
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        assert_eq!(read_message(&mut reader)["event"], json!("stopped"));
        (&editor).write_all(encode_lsp(&repl).as_bytes()).unwrap();
        let request = first_requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(request, repl);
        assert_eq!(read_message(&mut reader)["body"]["result"], json!("4"));
        drop(reader);
        drop(editor);

        // A restart starts running again: the same line is input.
        let editor = connect_editor(relay_port);
        let mut reader = LspReader::new(io::BufReader::new(&editor));
        (&editor).write_all(encode_lsp(&repl).as_bytes()).unwrap();
        let request = second_requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(request["command"], json!("intellij/processInput"));
        assert_eq!(request["arguments"], json!({ "text": "Ada\n" }));
        let response = read_message(&mut reader);
        assert_eq!(response["command"], json!("evaluate"));
        assert_eq!(response["request_seq"], json!(5));
        assert_eq!(response["body"]["result"], json!(""));
    }

    #[test]
    fn unchanged_messages_are_forwarded_byte_for_byte() {
        let raw =
            encode_lsp(&json!({ "type": "event", "event": "stopped", "body": {} })).into_bytes();
        assert_eq!(rewrite_message(raw.clone(), Direction::ToEditor, None), raw);
    }
}
