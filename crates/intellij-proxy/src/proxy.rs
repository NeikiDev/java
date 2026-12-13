//! The proxy in front of the IntelliJ server: library sources Zed can
//! open, a debug relay, and the completions, code actions and diagnostics
//! the server does not offer itself (see the modules for each).

use crate::argument_placeholders::{self, PendingResolves};
use crate::completion_triggers::{self, AddedTriggers};
use crate::existing_parentheses::ExistingParentheses;
use crate::import_progress::ImportProgress;
use crate::incoming::Incoming;
use crate::java_files::JavaFiles;
use crate::library_jobs::{Finished, Job, LibraryJobs};
use crate::maven_pom::MavenPom;
use crate::navigation_cache::{self, Foreign};
use crate::output::Output;
use crate::pending::PendingResponses;
use crate::project_reload::{self, ProjectReload};
use crate::refactoring_dialogs::{self, RefactoringDialogs};
#[cfg(unix)]
use crate::server_guard;
use crate::settings_reload::SettingsReload;
use crate::spring_properties::SpringProperties;
use crate::todo_comments::TodoDiagnostics;
use crate::void_semicolons::VoidSemicolons;
use crate::{
    completions, dap_relay, http, library_sources, lsp_info, navigation_links, related_tests,
};
use proxy_common::case_renames;
use proxy_common::contract::{
    interactive_refactorings_from_env_value, todo_tags_from_env_value, MethodArguments, ServerMode,
    DECOMPILED_DIR, INTERACTIVE_REFACTORINGS_ENV, LIBRARY_SOURCES_DIR, METHOD_ARGUMENTS_ENV,
    TODO_TAGS_ENV,
};
use proxy_common::server::{
    run_editor_input, run_server_output, serve_side_channel, shared_stdin, spawn_server,
    wait_for_exit, write_to_server, Launch, OutputRoute, PortFile, SharedWriter, OWNED_ID_MARKER,
};
use proxy_common::side_channel::{handle_http, LspChannel};
use proxy_common::{
    contains_subslice, encode_lsp, parse_lsp_content, raw_has_id, spawn_parent_monitor,
    zed_file_uri,
};
use serde_json::{json, Value};
use std::{
    env,
    io::Write,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
};

/// How long a worker waits for the server to generate a class stub.
const CLASS_STUB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long the proxy waits for debug sessions to end once the editor is
/// gone.
const DEBUG_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The same wait before the editor's `shutdown` request is passed on. Zed
/// kills the proxy 5 seconds after it sent that request, so this leaves the
/// server time to answer and the proxy time to stop what the server left.
const DEBUG_SHUTDOWN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

struct StdinContext {
    writer: SharedWriter,
    output: Output,
    /// Key completion in Spring Boot properties files.
    spring: Option<SpringProperties<Box<dyn Write + Send>>>,
    /// Completion in Maven `pom.xml` files.
    maven: Option<MavenPom>,
    /// The proxy's own completions in Java files.
    java: Option<JavaFiles<Box<dyn Write + Send>>>,
    /// Reloading the project.
    reload: Option<ProjectReload>,
    /// The characters the proxy added to those that start completion.
    triggers: AddedTriggers,
    /// With parameter names: the methods the editor asks to resolve.
    resolves: Option<PendingResolves>,
    /// The completion and resolve requests in front of a `(`.
    parentheses: ExistingParentheses,
    /// The completion and resolve requests at the end of a statement.
    semicolons: VoidSemicolons,
    /// Asks the user what refactorings need to know; `None` when turned off.
    dialogs: Option<RefactoringDialogs<Box<dyn Write + Send>>>,
    /// Reloads the workspace when the settings read at server start change.
    settings: Option<SettingsReload>,
}

struct StdoutContext {
    pending: Arc<PendingResponses>,
    /// Workers rewriting responses that reference library sources.
    library: Option<LibraryJobs>,
    /// The characters the proxy adds to those that start completion.
    triggers: AddedTriggers,
    /// Adds `TODO` comments to the server's diagnostics.
    todo: Option<TodoDiagnostics>,
    /// Shows the project import as progress.
    import: Option<ImportProgress>,
    /// What goes between the parentheses of a completed method.
    method_arguments: MethodArguments,
    /// The methods the editor asked to resolve, to complete the server's
    /// answers.
    resolves: PendingResolves,
    /// The answers whose methods lose their parentheses, because the
    /// document has them already.
    parentheses: ExistingParentheses,
    /// The answers whose `void` methods end a statement.
    semicolons: VoidSemicolons,
    /// Takes the server's questions to the user; `None` when turned off.
    dialogs: Option<RefactoringDialogs<Box<dyn Write + Send>>>,
}

/// Start the IntelliJ server and carry its messages until it or the editor
/// is gone.
pub fn run(launch: Launch, output: Output) {
    let port_file_name = ServerMode::Intellij.port_file_name(&launch.workspace);
    // A server of this worktree that outlived its proxy would hold the
    // instance directory, and the new server would not start.
    #[cfg(unix)]
    let record = server_guard::ServerWatch::prepare(&launch.workdir, &port_file_name);

    // Its own process group: the programs the IntelliJ server starts
    // (debuggees, builds) join it, so they can be stopped with the server.
    let mut child = spawn_server(&launch, true);
    lsp_info!(
        "{:?} process spawned (pid={})",
        ServerMode::Intellij,
        child.id()
    );
    // The server does not stop with the proxy (it has its own group): the
    // guard stops it if the proxy is killed.
    #[cfg(unix)]
    let server_watch = server_guard::ServerWatch::start(record, child.id());

    let child_stdin = shared_stdin(&mut child);
    let child_stdout = child.stdout.take().unwrap();
    let alive = Arc::new(AtomicBool::new(true));

    let owned_id_prefix = launch.owned_id_prefix();
    let pending = Arc::new(PendingResponses::new());
    let http_channel = LspChannel {
        writer: Arc::clone(&child_stdin),
        pending: Arc::clone(&pending),
        counter: Arc::new(AtomicU64::new(1)),
        owned_id_prefix: owned_id_prefix.as_str().into(),
    };
    library_sources::init_cache_root();
    let library = {
        let channel = http_channel.clone();
        library_sources::cache_root().map(|root| {
            LibraryJobs::start(output.clone(), root, move |uri| {
                fetch_class_stub(&channel, uri)
            })
        })
    };

    // Side channel for the extension's LSP requests (src/lsp.rs), such as
    // `start_debug_server`. Loopback only; the port file is per server so a
    // JDTLS and an IntelliJ proxy on the same worktree do not collide.
    let (listener, port_file, endpoint) = PortFile::publish(&launch.workdir, &port_file_name);

    let triggers = AddedTriggers::default();
    let reload = ProjectReload::new(http_channel.clone(), output.clone());
    let mut java = JavaFiles::new(http_channel.clone(), output.clone());
    java.offer_reload(reload.clone());
    let method_arguments =
        MethodArguments::from_env_value(env::var(METHOD_ARGUMENTS_ENV).ok().as_deref());
    lsp_info!(
        "Arguments of completed methods: {}",
        method_arguments.setting_value()
    );
    let resolves = PendingResolves::default();
    let parentheses = java.existing_parentheses();
    let semicolons = java.void_semicolons();
    let todo = {
        let tags = todo_tags_from_env_value(env::var(TODO_TAGS_ENV).ok().as_deref());
        lsp_info!("TODO comments reported as diagnostics: {tags:?}");
        java.report_todo_comments(&tags)
    };
    let dialogs = interactive_refactorings_from_env_value(
        env::var(INTERACTIVE_REFACTORINGS_ENV).ok().as_deref(),
    )
    .then(|| RefactoringDialogs::new(http_channel.clone(), output.clone()));
    lsp_info!("Refactorings that ask for a choice: {}", dialogs.is_some());

    // --- Thread 1: Zed stdin -> server stdin ---
    let stdin_context = StdinContext {
        writer: Arc::clone(&child_stdin),
        output: output.clone(),
        spring: Some(SpringProperties::new(
            http_channel.clone(),
            output.clone(),
            zed_file_uri(&launch.workspace, cfg!(windows)),
        )),
        maven: Some(MavenPom::new(output.clone())),
        java: Some(java),
        reload: Some(reload.clone()),
        triggers: triggers.clone(),
        resolves: (method_arguments == MethodArguments::ParameterNames).then(|| resolves.clone()),
        parentheses: parentheses.clone(),
        semicolons: semicolons.clone(),
        dialogs: dialogs.clone(),
        settings: Some(SettingsReload::new(reload.clone())),
    };
    // The stdio threads wake the main thread when they end, so it does not
    // have to poll the child to notice a closed transport.
    let main_thread = thread::current();
    let waker = main_thread.clone();
    let input_alive = Arc::clone(&alive);
    thread::spawn(move || {
        run_editor_input(&input_alive, |raw| {
            handle_editor_message(&stdin_context, raw)
        });
        waker.unpark();
    });

    // --- Thread 2: server stdout -> Zed stdout ---
    let stdout_context = StdoutContext {
        pending: Arc::clone(&pending),
        library,
        triggers,
        todo,
        import: Some(ImportProgress::new(
            output.clone(),
            &owned_id_prefix,
            reload,
        )),
        method_arguments,
        resolves,
        parentheses,
        semicolons,
        dialogs,
    };
    let waker = main_thread;
    let output_alive = Arc::clone(&alive);
    let stdout_output = output.clone();
    let stdout_thread = thread::spawn(move || {
        run_server_output(child_stdout, &output_alive, &stdout_output, |raw| {
            route_intellij_output(&stdout_context, raw)
        });
        waker.unpark();
    });

    // --- Thread 3: HTTP server for extension requests ---
    serve_side_channel(listener, Arc::clone(&alive), move |stream| {
        let channel = http_channel.clone();
        handle_http(stream, &endpoint, |request| http::answer(request, channel));
    });

    // --- Thread 4: Parent process monitor ---
    spawn_parent_monitor(Arc::clone(&alive), child.id());

    // Wait (woken by the stdio threads) so a broken editor/server transport
    // can terminate the child and release all pending proxy jobs instead of
    // waiting indefinitely in `Child::wait`.
    let status = wait_for_exit(&mut child, &alive, &output, || {
        // The editor is gone: end debug sessions while the server still
        // runs, so the programs they launched stop with them.
        dap_relay::end_all_sessions(DEBUG_SHUTDOWN_TIMEOUT);
    });
    alive.store(false, Ordering::Relaxed);
    // Programs the server started and left behind, such as a debugged Spring
    // Boot app still holding its port.
    #[cfg(unix)]
    server_watch.finish();
    let _ = stdout_thread.join();
    lsp_info!("{:?} process exited: {status:?}", ServerMode::Intellij);
    pending.clear();
    output.shutdown();
    port_file.remove();
}

/// Whether an editor message is the LSP `shutdown` request.
fn is_shutdown_request(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"shutdown\"")
        && parse_lsp_content(raw).is_some_and(|message| message["method"] == "shutdown")
}

/// Pass one editor message on, unless the proxy answers it itself; `false`
/// once the server is gone.
fn handle_editor_message(context: &StdinContext, raw: Vec<u8>) -> bool {
    if is_shutdown_request(&raw) {
        // The server's debugger stops with it; end its sessions first so
        // the programs they launched stop too.
        dap_relay::end_all_sessions(DEBUG_SHUTDOWN_REQUEST_TIMEOUT);
    }
    if kept_from_server(context, &raw) {
        return true;
    }
    let raw = announce_dialogs(context, raw);
    match route_intellij_input(raw) {
        IntellijInput::Forward(raw) => write_to_server(&context.writer, &raw),
        IntellijInput::Respond(response) => {
            context.output.send_value(&response);
            true
        }
        IntellijInput::Drop => true,
    }
}

/// A raw editor message that answers a request of the proxy (to create a
/// progress, to show a document, to ask the user), which the server must
/// not see.
fn proxy_request_answer(raw: &[u8]) -> Option<Value> {
    if !contains_subslice(raw, OWNED_ID_MARKER.as_bytes()) {
        return None;
    }
    parse_lsp_content(raw).filter(|message| {
        message.get("method").is_none()
            && message["id"]
                .as_str()
                .is_some_and(|id| id.contains(OWNED_ID_MARKER))
    })
}

/// Whether an editor message ends in the proxy, so the server must not see
/// it. Of a request the server answers, the proxy keeps what it rewrites
/// the answer with.
fn kept_from_server(context: &StdinContext, raw: &[u8]) -> bool {
    if let Some(answer) = proxy_request_answer(raw) {
        if let Some(reload) = &context.reload {
            reload.answered(&answer);
        }
        if let Some(dialogs) = &context.dialogs {
            dialogs.answered(answer);
        }
        return true;
    }
    // Parsed at most once, by the first feature that needs the JSON.
    let incoming = Incoming::new(raw);
    if let Some(settings) = &context.settings {
        settings.observe(&incoming);
    }
    if answered_by_proxy(context, &incoming) {
        return true;
    }
    if let Some(resolves) = &context.resolves {
        resolves.remember(&incoming);
    }
    context.parentheses.remember(&incoming);
    context.semicolons.remember(&incoming);
    false
}

/// Whether one of the proxy's own completion providers
/// answers this editor message, so the server must not see it. Java files
/// come first: their Javadoc completion starts at a trigger character only
/// the proxy asked for, which is otherwise answered with nothing.
fn answered_by_proxy(context: &StdinContext, incoming: &Incoming) -> bool {
    let spring = context.spring.as_ref();
    let maven = context.maven.as_ref();
    let java = context.java.as_ref();
    let reload = context.reload.as_ref();
    reload.is_some_and(|reload| reload.handle(incoming))
        || java.is_some_and(|java| java.handle(incoming))
        || context
            .triggers
            .answer_unrequested(incoming, &context.output)
        || spring.is_some_and(|spring| spring.handle(incoming))
        || maven.is_some_and(|maven| maven.handle(incoming))
}

/// The editor's `initialize` request, with the questions the proxy can ask
/// the user announced (see [`refactoring_dialogs`]).
fn announce_dialogs(context: &StdinContext, raw: Vec<u8>) -> Vec<u8> {
    if context.dialogs.is_none() || !refactoring_dialogs::may_be_initialize(&raw) {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    if refactoring_dialogs::announce(&mut message) {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    }
}

/// What to do with an editor message.
#[derive(Debug, PartialEq)]
enum IntellijInput {
    Forward(Vec<u8>),
    /// Answer the editor directly; the server never sees the request.
    Respond(Value),
    Drop,
}

/// Editor → server: map extracted library files back to their `jar:` URIs
/// (edits included, so the server's view of the document matches the
/// editor's), and keep JDTLS's decompiled classes, which this server never
/// opened, away from it. Everything else passes through untouched.
fn route_intellij_input(raw: Vec<u8>) -> IntellijInput {
    let has_library_file = contains_subslice(&raw, LIBRARY_SOURCES_DIR.as_bytes());
    let has_decompiled_file = contains_subslice(&raw, DECOMPILED_DIR.as_bytes());
    if !has_library_file && !has_decompiled_file {
        return IntellijInput::Forward(raw);
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return IntellijInput::Forward(raw);
    };
    // JDTLS's decompiled classes may be attached to this server too.
    if has_decompiled_file {
        match navigation_cache::route_foreign(&message, DECOMPILED_DIR) {
            Some(Foreign::Drop) => return IntellijInput::Drop,
            Some(Foreign::Respond(response)) => return IntellijInput::Respond(response),
            None => {}
        }
    }
    // Workspace roots are never library files; leave them alone.
    if matches!(
        message.get("method").and_then(Value::as_str),
        Some("initialize" | "workspace/didChangeWorkspaceFolders")
    ) {
        return IntellijInput::Forward(raw);
    }
    let restored = has_library_file
        && library_sources::cache_root()
            .is_some_and(|root| library_sources::restore_in(&mut message, root));
    if restored {
        IntellijInput::Forward(encode_lsp(&message).into_bytes())
    } else {
        IntellijInput::Forward(raw)
    }
}

/// Server → editor: answer proxy-injected HTTP requests, replace `jar:`
/// library URIs with extracted `file://` copies Zed can open, and add the
/// proxy's trigger characters and commands to the server's.
fn route_intellij_output(context: &StdoutContext, raw: Vec<u8>) -> OutputRoute {
    // Zed does not carry out a file rename that only changes case on a
    // disk that ignores case.
    let raw = case_renames::split_in_raw(raw);
    if let Some(route) = route_import_progress(context, &raw) {
        return route;
    }
    if let Some(route) = route_refactoring_dialog(context, &raw) {
        return route;
    }
    // Only the proxy's own requests are tracked here; their ids all carry
    // the owned prefix (`<proxy id>-proxy-`).
    let has_id = raw_has_id(&raw) && contains_subslice(&raw, OWNED_ID_MARKER.as_bytes());
    let has_jar_uri = contains_subslice(&raw, b"\"jar:") || contains_subslice(&raw, b"\"jrt:");
    let has_nav_link = navigation_links::may_contain_links(&raw);
    let has_completions = completions::may_be_completions(&raw);
    let adds_parameter_names = context.method_arguments == MethodArguments::ParameterNames;
    let mut has_parameter_names = adds_parameter_names && argument_placeholders::may_concern(&raw);
    let may_resolve = adds_parameter_names && context.resolves.may_answer(&raw);
    let may_lose_parentheses = context.parentheses.may_answer(&raw);
    let may_end_statement = context.semicolons.may_answer(&raw);
    let declares_triggers = completion_triggers::may_declare(&raw);
    let declares_commands = related_tests::may_declare(&raw);
    let todo = context.todo.as_ref().filter(|todo| todo.may_concern(&raw));
    let is_plain = !has_id
        && !has_jar_uri
        && !has_nav_link
        && !has_completions
        && !has_parameter_names
        && !may_resolve
        && !may_lose_parentheses
        && !may_end_statement;
    if is_plain && !declares_triggers && !declares_commands && todo.is_none() {
        return OutputRoute::Raw(raw);
    }
    let Some(message) = parse_lsp_content(&raw) else {
        return OutputRoute::Raw(raw);
    };
    let mut message = if has_id {
        match context.pending.route(message) {
            Some(message) => message,
            None => return OutputRoute::Consumed,
        }
    } else {
        message
    };
    let mut changed = false;
    if let Some(requested) = may_resolve
        .then(|| context.resolves.take(&message))
        .flatten()
    {
        changed |= argument_placeholders::complete_resolved(&mut message, &requested);
        has_parameter_names = true;
    }
    changed |= declares_triggers && context.triggers.add_to(&mut message);
    changed |= declares_commands && related_tests::declare_command(&mut message);
    changed |= declares_commands && project_reload::declare_command(&mut message);
    changed |= has_completions && completions::remove_repeated_items(&mut message);
    changed |= has_completions && completions::demote_unlikely_types(&mut message);
    changed |= has_completions && completions::mark_overloaded_constructors(&mut message);
    // Before the parameter names: a method that loses its parentheses gets
    // none.
    changed |= may_lose_parentheses && context.parentheses.remove_from(&mut message);
    changed |= has_parameter_names && argument_placeholders::add_to(&mut message);
    // After the parameter names: the `;` follows them.
    changed |= may_end_statement && context.semicolons.add_to(&mut message);
    changed |= todo.is_some_and(|todo| todo.complete(&mut message));
    let raw = if changed {
        encode_lsp(&message).into_bytes()
    } else {
        raw
    };
    // Nothing left to rewrite (most completion lists): send it from here.
    // Queueing it for the library workers would make it wait behind archive
    // extraction and class-stub requests, which can take seconds, and let
    // later server messages overtake the `initialize` result.
    if !has_jar_uri && !has_nav_link {
        return OutputRoute::Raw(raw);
    }
    let Some(root) = library_sources::cache_root() else {
        return OutputRoute::Raw(raw);
    };
    let is_response = message.get("method").is_none();
    let mut job = Job {
        raw,
        message,
        has_jar_uri,
        has_nav_link,
    };
    if is_response {
        if let Some(library) = &context.library {
            match library.submit(job) {
                Ok(()) => return OutputRoute::Consumed,
                Err(returned) => job = returned,
            }
        }
    }
    match job.finish(root, None) {
        Finished::Raw(raw) => OutputRoute::Raw(raw),
        Finished::Value(message) => OutputRoute::Value(message),
    }
}

/// The server's notifications about the project import, which the editor
/// gets as progress and log lines instead.
fn route_import_progress(context: &StdoutContext, raw: &[u8]) -> Option<OutputRoute> {
    let progress = context.import.as_ref()?;
    if !ImportProgress::may_concern(raw) {
        return None;
    }
    let message = parse_lsp_content(raw)?;
    progress.handle(&message).then_some(OutputRoute::Consumed)
}

/// The server's questions to the user during a refactoring, which the
/// proxy asks in its place.
fn route_refactoring_dialog(context: &StdoutContext, raw: &[u8]) -> Option<OutputRoute> {
    let dialogs = context.dialogs.as_ref()?;
    if !refactoring_dialogs::may_concern(raw) {
        return None;
    }
    let message = parse_lsp_content(raw)?;
    dialogs.handle(message).then_some(OutputRoute::Consumed)
}

/// The stub source the IntelliJ server generates for a class file
/// (`workspace/textDocumentContent`, which it offers for `jar:` and `jrt:`).
fn fetch_class_stub<W: Write>(channel: &LspChannel<W>, uri: &str) -> Option<String> {
    let response = channel.send_request(
        "workspace/textDocumentContent".into(),
        json!({ "uri": uri }),
        CLASS_STUB_TIMEOUT,
    );
    response
        .pointer("/result/text")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{documents, todo_comments};
    use serde_json::json;
    use std::path::Path;
    use std::sync::Mutex;

    struct RoutingFixture {
        writer: SharedWriter,
        pending: Arc<PendingResponses>,
        output: Output,
        resolves: PendingResolves,
        parentheses: ExistingParentheses,
        semicolons: VoidSemicolons,
    }

    impl RoutingFixture {
        fn new() -> Self {
            Self {
                writer: Arc::new(Mutex::new(Box::new(Vec::new()))),
                pending: Arc::new(PendingResponses::new()),
                output: Output::start(),
                resolves: PendingResolves::default(),
                parentheses: ExistingParentheses::default(),
                semicolons: VoidSemicolons::default(),
            }
        }

        fn stdin_context(&self) -> StdinContext {
            StdinContext {
                writer: Arc::clone(&self.writer),
                output: self.output.clone(),
                spring: None,
                maven: None,
                java: None,
                reload: None,
                triggers: AddedTriggers::default(),
                resolves: Some(self.resolves.clone()),
                parentheses: self.parentheses.clone(),
                semicolons: self.semicolons.clone(),
                dialogs: None,
                settings: None,
            }
        }

        fn stdout_context(&self) -> StdoutContext {
            StdoutContext {
                pending: Arc::clone(&self.pending),
                library: None,
                triggers: AddedTriggers::default(),
                todo: None,
                import: None,
                method_arguments: MethodArguments::default(),
                resolves: self.resolves.clone(),
                parentheses: self.parentheses.clone(),
                semicolons: self.semicolons.clone(),
                dialogs: None,
            }
        }
    }

    impl Drop for RoutingFixture {
        fn drop(&mut self) {
            self.output.shutdown();
        }
    }

    fn frame(value: &Value) -> Vec<u8> {
        encode_lsp(value).into_bytes()
    }

    #[test]
    fn only_the_shutdown_request_is_one() {
        let shutdown = json!({ "jsonrpc": "2.0", "id": 9, "method": "shutdown" });
        assert!(is_shutdown_request(&frame(&shutdown)));
        let command = json!({
            "jsonrpc": "2.0", "id": 10, "method": "workspace/executeCommand",
            "params": { "command": "shutdown" }
        });
        assert!(!is_shutdown_request(&frame(&command)));
    }

    #[test]
    fn intellij_capabilities_get_the_proxys_trigger_characters_and_commands() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        let initialize = json!({ "jsonrpc": "2.0", "id": 0, "result": { "capabilities": {
            "completionProvider": { "triggerCharacters": ["."] },
            "executeCommandProvider": { "commands": ["start_debug_server"] }
        } } });
        // Passed on at once, not queued behind library jobs.
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&initialize)) else {
            panic!("the initialize result is passed on at once");
        };
        let capabilities = &parse_lsp_content(&raw).unwrap()["result"]["capabilities"];
        assert_eq!(
            capabilities["completionProvider"]["triggerCharacters"],
            json!([".", "*"])
        );
        assert_eq!(
            capabilities["executeCommandProvider"]["commands"],
            json!([
                "start_debug_server",
                related_tests::OPEN_COMMAND,
                project_reload::RELOAD_COMMAND
            ])
        );
    }

    #[test]
    fn only_answers_to_the_proxys_requests_are_held_back() {
        let progress = json!({ "jsonrpc": "2.0", "id": "abc-proxy-progress-1", "result": null });
        assert_eq!(proxy_request_answer(&frame(&progress)), Some(progress));
        let shown =
            json!({ "jsonrpc": "2.0", "id": "abc-proxy-show-2", "result": { "success": true } });
        assert!(proxy_request_answer(&frame(&shown)).is_some());
        let request = json!({ "jsonrpc": "2.0", "id": 4, "method": "x", "params": "-proxy-" });
        assert!(proxy_request_answer(&frame(&request)).is_none());
        let other = json!({ "jsonrpc": "2.0", "id": 4, "result": "-proxy-" });
        assert!(proxy_request_answer(&frame(&other)).is_none());
    }

    #[test]
    fn refactoring_questions_are_announced_and_taken_from_the_server() {
        let fixture = RoutingFixture::new();
        let channel = LspChannel {
            writer: Arc::clone(&fixture.writer),
            pending: Arc::clone(&fixture.pending),
            counter: Arc::new(AtomicU64::new(1)),
            owned_id_prefix: "abc-proxy-".into(),
        };
        let dialogs = RefactoringDialogs::new(channel, Output::start_with_writer(std::io::sink()));
        let stdin = StdinContext {
            dialogs: Some(dialogs.clone()),
            ..fixture.stdin_context()
        };
        let initialize = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "capabilities": {} }
        });
        let announced = parse_lsp_content(&announce_dialogs(&stdin, frame(&initialize))).unwrap();
        assert_eq!(
            announced["params"]["capabilities"]["experimental"]["actionChooser"],
            json!(true)
        );
        assert_eq!(
            announce_dialogs(&fixture.stdin_context(), frame(&initialize)),
            frame(&initialize),
            "turned off"
        );

        let question = json!({
            "jsonrpc": "2.0", "method": "intellij/chooseAction",
            "params": { "title": "Choose", "entries": [] }
        });
        let off = fixture.stdout_context();
        assert_eq!(
            route_intellij_output(&off, frame(&question)),
            OutputRoute::Raw(frame(&question))
        );
        let on = StdoutContext {
            dialogs: Some(dialogs),
            ..fixture.stdout_context()
        };
        assert_eq!(
            route_intellij_output(&on, frame(&question)),
            OutputRoute::Consumed
        );
    }

    #[test]
    fn intellij_server_never_sees_jdtls_decompiled_sources() {
        let uri = "file:///tmp/jdtls_decompiled/session_x/uri_y/String.java";
        let did_open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri } }
        });
        assert_eq!(route_intellij_input(frame(&did_open)), IntellijInput::Drop);

        let definition = json!({
            "jsonrpc": "2.0",
            "id": "d-1",
            "method": "textDocument/definition",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 1, "character": 2 } }
        });
        assert_eq!(
            route_intellij_input(frame(&definition)),
            IntellijInput::Respond(json!({ "jsonrpc": "2.0", "id": "d-1", "result": null }))
        );

        let project_hover = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": "file:///p/A.java" } }
        });
        assert_eq!(
            route_intellij_input(frame(&project_hover)),
            IntellijInput::Forward(frame(&project_hover))
        );
    }

    #[test]
    fn intellij_responses_without_library_links_skip_the_library_workers() {
        let fixture = RoutingFixture::new();
        let mut context = fixture.stdout_context();
        let root: &'static Path = Box::leak(std::env::temp_dir().into_boxed_path());
        context.library = Some(LibraryJobs::start(fixture.output.clone(), root, |_| None));
        // A completion list goes out from the output thread itself instead
        // of waiting behind archive extraction on a worker.
        let completion = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": { "isIncomplete": false, "items": [{ "label": "List", "sortText": "a" }] }
        });
        assert_eq!(
            route_intellij_output(&context, frame(&completion)),
            OutputRoute::Raw(frame(&completion))
        );
    }

    #[test]
    fn intellij_output_router_puts_parameter_names_into_completed_methods() {
        let fixture = RoutingFixture::new();
        let mut context = fixture.stdout_context();
        let completion = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": { "isIncomplete": true, "items": [{
                "label": "register",
                "kind": 2,
                "sortText": "a",
                "labelDetails": { "detail": "(String name, String email)" },
                "textEdit": {
                    "range": { "start": { "line": 1, "character": 8 }, "end": { "line": 1, "character": 11 } },
                    "newText": "register()"
                }
            }] }
        });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&completion)) else {
            panic!("a completion list is sent from the output thread");
        };
        let item = &parse_lsp_content(&raw).unwrap()["result"]["items"][0];
        assert_eq!(
            item["textEdit"]["newText"],
            json!("register(${1:name}, ${2:email})")
        );
        assert_eq!(item["insertTextFormat"], json!(2));

        context.method_arguments = MethodArguments::Off;
        assert_eq!(
            route_intellij_output(&context, frame(&completion)),
            OutputRoute::Raw(frame(&completion))
        );
    }

    #[test]
    fn intellij_output_router_keeps_parentheses_that_are_in_the_document() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        // `kunde.regis|();`
        fixture.parentheses.completion_requested(
            &json!(4),
            "class A {\n  void a() { kunde.regis(); }\n}",
            &json!({ "line": 1, "character": 24 }),
        );
        let completion = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": { "isIncomplete": false, "items": [{
                "label": "register",
                "kind": 2,
                "labelDetails": { "detail": "(String name, String email)" },
                "textEdit": {
                    "range": { "start": { "line": 1, "character": 19 }, "end": { "line": 1, "character": 24 } },
                    "newText": "register()"
                }
            }] }
        });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&completion)) else {
            panic!("a completion list is sent from the output thread");
        };
        let item = &parse_lsp_content(&raw).unwrap()["result"]["items"][0];
        // No second pair, and no parameter names that would need one.
        assert_eq!(item["textEdit"]["newText"], json!("register"));
    }

    #[test]
    fn intellij_output_router_ends_void_methods_at_the_end_of_a_statement() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        // `termin.setUhr|`
        fixture.semicolons.completion_requested(
            &json!(5),
            "class A {\n  void a() { termin.setUhr\n  }\n}",
            &json!({ "line": 1, "character": 26 }),
        );
        let range = json!({ "start": { "line": 1, "character": 20 }, "end": { "line": 1, "character": 26 } });
        let completion = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": { "isIncomplete": false, "items": [{
                "label": "setUhrzeitVon",
                "kind": 2,
                "labelDetails": { "detail": "(LocalTime uhrzeitVon)", "description": "void" },
                "textEdit": { "range": range, "newText": "setUhrzeitVon()" }
            }] }
        });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&completion)) else {
            panic!("a completion list is sent from the output thread");
        };
        let listed = parse_lsp_content(&raw).unwrap()["result"]["items"][0].clone();
        assert_eq!(
            listed["textEdit"]["newText"],
            json!("setUhrzeitVon(${1:uhrzeitVon});")
        );

        let request = frame(&json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "completionItem/resolve",
            "params": listed
        }));
        assert!(!kept_from_server(&fixture.stdin_context(), &request));
        let answer = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "result": {
                "label": "setUhrzeitVon",
                "textEdit": { "range": range, "newText": "setUhrzeitVon()" }
            }
        });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&answer)) else {
            panic!("a resolved item is sent from the output thread");
        };
        assert_eq!(
            parse_lsp_content(&raw).unwrap()["result"]["textEdit"]["newText"],
            json!("setUhrzeitVon(${1:uhrzeitVon});")
        );
    }

    #[test]
    fn intellij_output_router_completes_resolved_methods_from_the_request() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        let range = json!({ "start": { "line": 1, "character": 8 }, "end": { "line": 1, "character": 11 } });
        let listed = json!({
            "label": "register",
            "kind": 2,
            "labelDetails": { "detail": "(String name, String email)" },
            "insertTextFormat": 2,
            "textEdit": { "range": range, "newText": "register(${1:name}, ${2:email})" }
        });
        let request = frame(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "completionItem/resolve",
            "params": listed
        }));
        assert!(!kept_from_server(&fixture.stdin_context(), &request));
        // The answer has neither `labelDetails` nor `kind`.
        let answer = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "result": {
                "label": "register",
                "documentation": "Registers a customer.",
                "textEdit": { "range": range, "newText": "register()" }
            }
        });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&answer)) else {
            panic!("a resolved item is sent from the output thread");
        };
        let item = &parse_lsp_content(&raw).unwrap()["result"];
        assert_eq!(
            item["textEdit"]["newText"],
            json!("register(${1:name}, ${2:email})")
        );
        assert_eq!(item["insertTextFormat"], json!(2));
        assert_eq!(item["documentation"], json!("Registers a customer."));
        // Answered: a later message with the same id is left alone.
        assert_eq!(
            route_intellij_output(&context, frame(&answer)),
            OutputRoute::Raw(frame(&answer))
        );
    }

    #[test]
    fn intellij_input_keeps_only_completion_requests_the_server_answers() {
        let fixture = RoutingFixture::new();
        let java = JavaFiles::new(
            LspChannel {
                writer: Arc::clone(&fixture.writer),
                pending: Arc::clone(&fixture.pending),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "routing-test-".into(),
            },
            fixture.output.clone(),
        );
        let parentheses = java.existing_parentheses();
        let triggers = AddedTriggers::default();
        triggers.add_to(&mut json!({
            "id": 1,
            "result": { "capabilities": { "completionProvider": {} } }
        }));
        let context = StdinContext {
            java: Some(java),
            triggers,
            parentheses: parentheses.clone(),
            ..fixture.stdin_context()
        };
        let uri = "file:///p/A.java";
        let opened = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": "int x = a *(b);" } }
        });
        assert!(!kept_from_server(&context, &frame(&opened)));
        // The cursor behind `*`, in front of `(`.
        let completion = |id: u64, trigger: Value| {
            frame(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "textDocument/completion",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": { "line": 0, "character": 11 },
                    "context": trigger
                }
            }))
        };
        let answer = frame(&json!({ "jsonrpc": "2.0", "id": 2, "result": [] }));

        // Started by the proxy's `*`: answered with nothing, the server
        // never sees it, so nothing waits for its answer.
        let typed = json!({ "triggerKind": 2, "triggerCharacter": "*" });
        assert!(kept_from_server(&context, &completion(2, typed)));
        assert!(!parentheses.may_answer(&answer));

        let invoked = json!({ "triggerKind": 1 });
        assert!(!kept_from_server(&context, &completion(3, invoked)));
        assert!(parentheses.may_answer(&answer));
    }

    #[test]
    fn rename_results_reach_the_editor() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        // No such file on this disk, so the rename stays a single step.
        let rename = json!({ "jsonrpc": "2.0", "id": 12, "result": { "documentChanges": [{
            "kind": "rename",
            "oldUri": "file:///missing/project/PersonDTO.java",
            "newUri": "file:///missing/project/PersonDto.java"
        }] } });
        let raw = frame(&rename);

        assert_eq!(
            route_intellij_output(&context, raw.clone()),
            OutputRoute::Raw(raw)
        );
    }

    #[test]
    fn intellij_output_router_adds_todo_comments_to_diagnostics() {
        let fixture = RoutingFixture::new();
        let documents = documents::Documents::default();
        let todo = TodoDiagnostics::new(
            todo_comments::Tags::new(&["TODO".to_string()]),
            documents.clone(),
        );
        let mut context = fixture.stdout_context();
        context.todo = Some(todo.clone());
        let uri = "file:///p/A.java";
        let did_open = json!({
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "version": 1, "text": "// TODO later\n" } }
        });
        documents::track(&mut documents.lock().unwrap(), uri, &did_open);
        todo.track(uri, &did_open);
        todo.request(
            uri,
            &json!({ "id": 5, "method": "textDocument/diagnostic", "params": { "textDocument": { "uri": uri } } }),
        );

        let answer =
            json!({ "jsonrpc": "2.0", "id": 5, "result": { "kind": "full", "items": [] } });
        let OutputRoute::Raw(raw) = route_intellij_output(&context, frame(&answer)) else {
            panic!("expected a frame");
        };
        let routed = parse_lsp_content(&raw).unwrap();
        assert_eq!(routed["result"]["items"][0]["message"], json!("TODO later"));

        // Other server messages pass through untouched.
        let hover = json!({ "jsonrpc": "2.0", "id": 6, "result": { "contents": "x" } });
        assert_eq!(
            route_intellij_output(&context, frame(&hover)),
            OutputRoute::Raw(frame(&hover))
        );
    }
}
