mod argument_placeholders;
mod code_generation;
mod completion_triggers;
mod completions;
mod console_colors;
mod dap_relay;
mod decompile;
mod document_symbols;
mod documents;
mod existing_parentheses;
mod file_templates;
mod http;
mod import_progress;
mod incoming;
mod java_files;
mod java_source;
mod javadoc;
mod json_walk;
mod library_jobs;
mod library_sources;
mod log;
mod maven_pom;
mod method_items;
mod navigation_cache;
mod navigation_links;
mod output;
mod pending;
mod query_methods;
mod related_tests;
mod spring_data;
mod spring_properties;
mod stack_trace_links;
mod tcp;
mod test_runner;
mod todo_comments;
mod user_temp;

use argument_placeholders::PendingResolves;
use completion_triggers::AddedTriggers;
use completions::{process_completions, sanitize_resolved_completion};
use decompile::{DecompileCoordinator, Priority, RewriteJob, RewriteMode, SharedWriter};
use existing_parentheses::ExistingParentheses;
use http::{handle_http, LspChannel};
use import_progress::ImportProgress;
use incoming::Incoming;
use java_files::JavaFiles;
use library_jobs::{Finished, Job, LibraryJobs};
use maven_pom::MavenPom;
use navigation_cache::Foreign;
use output::Output;
use pending::PendingResponses;
use proxy_common::contract::{
    sha1_hex, todo_tags_from_env_value, MethodArguments, ServerMode, DECOMPILED_DIR,
    LIBRARY_SOURCES_DIR, METHOD_ARGUMENTS_ENV, SERVER_MODE_ENV, TODO_TAGS_ENV,
};
use proxy_common::{
    contains_subslice, encode_lsp, file_uri_to_path, parse_lsp_content, raw_has_id, send_cancel,
    spawn_parent_monitor, zed_file_uri, LspReader,
};
use serde_json::{json, Value};
use spring_properties::SpringProperties;
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    io::{self, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{self, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
};
use todo_comments::TodoDiagnostics;

/// How long a worker waits for the server to generate a class stub.
const CLASS_STUB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often the main thread looks at the server process when nothing woke
/// it. The stdio threads wake it as soon as either side of the transport
/// closes, so this only bounds how late a failed write to the editor is
/// noticed. Kept long so an idle proxy does not wake the CPU 20 times a
/// second.
const EXIT_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Part of every proxy-owned request id (`<proxy id>-proxy-<kind>-<n>`).
const OWNED_ID_MARKER: &str = "-proxy-";

fn server_mode() -> ServerMode {
    static MODE: OnceLock<ServerMode> = OnceLock::new();
    *MODE.get_or_init(|| ServerMode::from_env_value(env::var(SERVER_MODE_ENV).ok().as_deref()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteKind {
    Locations,
    Documentation,
    Completion,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackedRequest {
    token: u64,
    method: String,
    rewrite: RewriteKind,
    original_params: Option<Value>,
}

impl TrackedRequest {
    fn new(token: u64, method: &str, rewrite: RewriteKind, original_params: Option<Value>) -> Self {
        Self {
            token,
            method: method.to_string(),
            rewrite,
            original_params,
        }
    }
}

#[derive(Default)]
struct SuppressedResponses {
    ids: HashSet<Value>,
}

impl SuppressedResponses {
    fn insert(&mut self, id: Value) {
        self.ids.insert(id);
    }

    fn contains(&self, id: &Value) -> bool {
        self.ids.contains(id)
    }

    fn take(&mut self, id: &Value) -> bool {
        self.ids.remove(id)
    }
}

type TrackedRequests = Arc<Mutex<HashMap<Value, TrackedRequest>>>;
type ActiveRewrites = Arc<Mutex<HashMap<Value, u64>>>;
type SharedSuppressedResponses = Arc<Mutex<SuppressedResponses>>;
type LatestWorkspaceJob = Arc<Mutex<Option<u64>>>;

struct StdinContext {
    writer: SharedWriter,
    alive: Arc<AtomicBool>,
    tracked: TrackedRequests,
    active: ActiveRewrites,
    jobs: Arc<AtomicU64>,
    decompile: DecompileCoordinator,
    output: Output,
    suppressed: SharedSuppressedResponses,
    latest_workspace: LatestWorkspaceJob,
    /// IntelliJ mode: key completion in Spring Boot properties files.
    spring: Option<SpringProperties<Box<dyn Write + Send>>>,
    /// IntelliJ mode: completion in Maven `pom.xml` files.
    maven: Option<MavenPom>,
    /// IntelliJ mode: the proxy's own completions in Java files.
    java: Option<JavaFiles<Box<dyn Write + Send>>>,
    /// IntelliJ mode: the characters the proxy added to those that start
    /// completion.
    triggers: AddedTriggers,
    /// IntelliJ mode with parameter names: the methods the editor asks to
    /// resolve.
    resolves: Option<PendingResolves>,
    /// IntelliJ mode: the completion and resolve requests in front of a `(`.
    parentheses: Option<ExistingParentheses>,
}

struct StdoutContext {
    pending: Arc<PendingResponses>,
    alive: Arc<AtomicBool>,
    tracked: TrackedRequests,
    active: ActiveRewrites,
    decompile: DecompileCoordinator,
    output: Output,
    suppressed: SharedSuppressedResponses,
    latest_workspace: LatestWorkspaceJob,
    /// IntelliJ mode: workers rewriting responses that reference library
    /// sources.
    library: Option<LibraryJobs>,
    /// IntelliJ mode: the characters the proxy adds to those that start
    /// completion.
    triggers: AddedTriggers,
    /// IntelliJ mode: adds `TODO` comments to the server's diagnostics.
    todo: Option<TodoDiagnostics>,
    /// IntelliJ mode: shows the project import as progress.
    import: Option<ImportProgress>,
    /// IntelliJ mode: what goes between the parentheses of a completed
    /// method.
    method_arguments: MethodArguments,
    /// IntelliJ mode: the methods the editor asked to resolve, to complete
    /// the server's answers.
    resolves: PendingResolves,
    /// IntelliJ mode: the answers whose methods lose their parentheses,
    /// because the document has them already.
    parentheses: ExistingParentheses,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputRoute {
    Forward,
    Consumed,
}

#[derive(Debug, PartialEq)]
enum OutputRoute {
    Raw(Vec<u8>),
    Value(Value),
    Consumed,
}

fn main() {
    let output = Output::start();
    log::init(output.clone());

    let args: Vec<String> = env::args().skip(1).collect();

    if args.len() < 2 {
        eprintln!("Usage: java-lsp-proxy <workdir> <bin> [args...]");
        lsp_error!("Usage: java-lsp-proxy <workdir> <bin> [args...]");
        process::exit(1);
    }

    let workdir = &args[0];
    let bin = &args[1];
    let child_args = &args[2..];

    lsp_info!("java-lsp-proxy starting: bin={bin}, workdir={workdir}");

    let workspace = env::current_dir().unwrap().to_string_lossy().into_owned();
    let proxy_id = sha1_hex(workspace.trim_end_matches('/'));

    // Spawn the server (through the shell on Windows for .bat/.cmd files).
    #[cfg(windows)]
    let mut cmd = if bin.ends_with(".bat") || bin.ends_with(".cmd") {
        let mut shell = Command::new("cmd");
        shell.arg("/C").arg(bin);
        shell
    } else {
        Command::new(bin)
    };
    #[cfg(not(windows))]
    let mut cmd = Command::new(bin);
    cmd.args(child_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    // Its own process group: the programs the IntelliJ server starts
    // (debuggees, builds) join it, so they can be stopped with the server.
    // JDTLS launches no debuggees; its build daemons are left alone.
    #[cfg(unix)]
    if server_mode() == ServerMode::Intellij {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }

    let mut child = cmd.spawn().unwrap_or_else(|e| {
        eprintln!("Failed to spawn {bin}: {e}");
        lsp_error!("Failed to spawn {bin}: {e}");
        process::exit(1);
    });

    lsp_info!("{:?} process spawned (pid={})", server_mode(), child.id());

    let child_stdin: SharedWriter = Arc::new(Mutex::new(Box::new(child.stdin.take().unwrap())));
    let child_stdout = child.stdout.take().unwrap();
    let alive = Arc::new(AtomicBool::new(true));

    let owned_id_prefix = format!("{proxy_id}{OWNED_ID_MARKER}");
    let pending = Arc::new(PendingResponses::new());
    let decompile = match server_mode() {
        ServerMode::Jdtls => DecompileCoordinator::new(
            Arc::clone(&child_stdin),
            Arc::clone(&pending),
            owned_id_prefix.clone(),
        ),
        ServerMode::Intellij => DecompileCoordinator::inactive(
            Arc::clone(&child_stdin),
            Arc::clone(&pending),
            owned_id_prefix.clone(),
        ),
    };
    let id_counter = Arc::new(AtomicU64::new(1));
    let http_channel = LspChannel {
        writer: Arc::clone(&child_stdin),
        pending: Arc::clone(&pending),
        counter: Arc::clone(&id_counter),
        owned_id_prefix: owned_id_prefix.as_str().into(),
    };
    let library = match server_mode() {
        ServerMode::Jdtls => None,
        ServerMode::Intellij => {
            library_sources::init_cache_root();
            let channel = http_channel.clone();
            library_sources::cache_root().map(|root| {
                LibraryJobs::start(output.clone(), root, move |uri| {
                    fetch_class_stub(&channel, uri)
                })
            })
        }
    };

    // Side channel for the extension's LSP requests (src/lsp.rs): JDTLS
    // class-path/main-class/debug-session queries, and the IntelliJ server's
    // `start_debug_server`. Loopback only; the port file is per server so a
    // JDTLS and an IntelliJ proxy on the same worktree do not collide.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let port_file = Path::new(workdir)
        .join("proxy")
        .join(server_mode().port_file_name(&workspace));
    fs::create_dir_all(port_file.parent().unwrap()).unwrap();
    fs::write(&port_file, port.to_string()).unwrap();
    lsp_info!("HTTP server listening on 127.0.0.1:{port}");

    let job_counter = Arc::new(AtomicU64::new(1));

    // Track requests whose responses may contain jdt:// URIs so they can be
    // intercepted and rewritten.
    let tracked_ids: TrackedRequests = Arc::new(Mutex::new(HashMap::new()));
    let active_rewrites: ActiveRewrites = Arc::new(Mutex::new(HashMap::new()));
    let suppressed_responses = Arc::new(Mutex::new(SuppressedResponses::default()));
    let latest_workspace_job = Arc::new(Mutex::new(None::<u64>));
    let triggers = AddedTriggers::default();

    let mut java = (server_mode() == ServerMode::Intellij)
        .then(|| JavaFiles::new(http_channel.clone(), output.clone()));
    let method_arguments =
        MethodArguments::from_env_value(env::var(METHOD_ARGUMENTS_ENV).ok().as_deref());
    if server_mode() == ServerMode::Intellij {
        lsp_info!(
            "Arguments of completed methods: {}",
            method_arguments.setting_value()
        );
    }
    let resolves = PendingResolves::default();
    let parentheses = java
        .as_ref()
        .map(JavaFiles::existing_parentheses)
        .unwrap_or_default();
    let todo = java.as_mut().and_then(|java| {
        let tags = todo_tags_from_env_value(env::var(TODO_TAGS_ENV).ok().as_deref());
        lsp_info!("TODO comments reported as diagnostics: {tags:?}");
        java.report_todo_comments(&tags)
    });

    // --- Thread 1: Zed stdin -> JDTLS stdin ---
    let stdin_context = StdinContext {
        writer: Arc::clone(&child_stdin),
        alive: Arc::clone(&alive),
        tracked: Arc::clone(&tracked_ids),
        active: Arc::clone(&active_rewrites),
        jobs: Arc::clone(&job_counter),
        decompile: decompile.clone(),
        output: output.clone(),
        suppressed: Arc::clone(&suppressed_responses),
        latest_workspace: Arc::clone(&latest_workspace_job),
        spring: (server_mode() == ServerMode::Intellij).then(|| {
            SpringProperties::new(
                http_channel.clone(),
                output.clone(),
                zed_file_uri(&workspace, cfg!(windows)),
            )
        }),
        maven: (server_mode() == ServerMode::Intellij).then(|| MavenPom::new(output.clone())),
        java,
        triggers: triggers.clone(),
        resolves: (server_mode() == ServerMode::Intellij
            && method_arguments == MethodArguments::ParameterNames)
            .then(|| resolves.clone()),
        parentheses: (server_mode() == ServerMode::Intellij).then(|| parentheses.clone()),
    };
    // The stdio threads wake the main thread when they end, so it does not
    // have to poll the child to notice a closed transport.
    let main_thread = thread::current();
    let waker = main_thread.clone();
    thread::spawn(move || {
        run_zed_input(stdin_context);
        waker.unpark();
    });

    // --- Thread 2: JDTLS stdout -> Zed stdout ---
    let stdout_context = StdoutContext {
        pending: Arc::clone(&pending),
        alive: Arc::clone(&alive),
        tracked: Arc::clone(&tracked_ids),
        active: Arc::clone(&active_rewrites),
        decompile: decompile.clone(),
        output: output.clone(),
        suppressed: Arc::clone(&suppressed_responses),
        latest_workspace: Arc::clone(&latest_workspace_job),
        library,
        triggers,
        todo,
        import: (server_mode() == ServerMode::Intellij)
            .then(|| ImportProgress::new(output.clone(), &owned_id_prefix)),
        method_arguments,
        resolves,
        parentheses,
    };
    let waker = main_thread;
    let stdout_thread = thread::spawn(move || {
        run_jdtls_output(child_stdout, stdout_context);
        waker.unpark();
    });

    // --- Thread 3: HTTP server for extension requests ---
    let http_alive = Arc::clone(&alive);
    thread::spawn(move || {
        for stream in listener.incoming() {
            if !http_alive.load(Ordering::Relaxed) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let channel = http_channel.clone();
            thread::spawn(move || handle_http(stream, channel));
        }
    });

    // --- Thread 4: Parent process monitor ---
    spawn_parent_monitor(Arc::clone(&alive), child.id());

    // Wait (woken by the stdio threads) so a broken editor/server transport
    // can terminate the child and release all pending proxy jobs instead of
    // waiting indefinitely in `Child::wait`.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if alive.load(Ordering::Relaxed) && !output.failed() => {
                thread::park_timeout(EXIT_CHECK_INTERVAL);
            }
            Ok(None) => {
                // The editor is gone: end debug sessions while the server
                // still runs, so the programs they launched stop with them.
                dap_relay::end_all_sessions(DEBUG_SHUTDOWN_TIMEOUT);
                kill_server(&mut child);
                break child.wait();
            }
            Err(error) => break Err(error),
        }
    };
    alive.store(false, Ordering::Relaxed);
    // Programs the server started and left behind, such as a debugged Spring
    // Boot app still holding its port.
    #[cfg(unix)]
    if server_mode() == ServerMode::Intellij {
        stop_process_group(child.id());
    }
    let _ = stdout_thread.join();
    lsp_info!("{:?} process exited: {status:?}", server_mode());
    pending.clear();
    decompile.shutdown();
    output.shutdown();
    decompile.cleanup_cache();
    let _ = fs::remove_file(&port_file);
}

/// How long the proxy waits for debug sessions to end once the editor is
/// gone.
const DEBUG_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The same wait before the editor's `shutdown` request is passed on. Zed
/// kills the proxy 5 seconds after it sent that request, so this leaves the
/// server time to answer and the proxy time to stop what the server left.
const DEBUG_SHUTDOWN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long processes left in the server's group get to exit after SIGTERM.
#[cfg(unix)]
const GROUP_TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Stop the server, with the processes it started where the platform allows.
fn kill_server(child: &mut process::Child) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/pid", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

/// Stop what is left of the server's process group (its leader, the
/// server, has exited): SIGTERM first, so a Spring Boot app shuts down
/// cleanly, then SIGKILL for whatever is still there after the grace time.
#[cfg(unix)]
fn stop_process_group(group: u32) {
    // Never 0 or 1: those would signal the proxy's own group or every process.
    let Some(group) = libc::pid_t::try_from(group).ok().filter(|group| *group > 1) else {
        return;
    };
    let signal = |signal| unsafe { libc::killpg(group, signal) } == 0;
    if !signal(libc::SIGTERM) {
        return;
    }
    lsp_info!("Stopping processes the server left behind");
    let deadline = std::time::Instant::now() + GROUP_TERM_GRACE;
    while std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(100));
        if !signal(0) {
            return;
        }
    }
    lsp_warn!("Processes the server left behind ignored SIGTERM; killing them");
    signal(libc::SIGKILL);
}

/// Whether an editor message is the LSP `shutdown` request.
fn is_shutdown_request(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"shutdown\"")
        && parse_lsp_content(raw).is_some_and(|message| message["method"] == "shutdown")
}

fn run_zed_input(context: StdinContext) {
    let stdin = io::stdin().lock();
    let mut reader = LspReader::new(BufReader::new(stdin));
    while context.alive.load(Ordering::Relaxed) {
        let raw = match reader.read_message() {
            Ok(Some(raw)) => raw,
            Ok(None) | Err(_) => break,
        };
        if server_mode() == ServerMode::Intellij {
            if is_shutdown_request(&raw) {
                // The server's debugger stops with it; end its sessions
                // first so the programs they launched stop too.
                dap_relay::end_all_sessions(DEBUG_SHUTDOWN_REQUEST_TIMEOUT);
            }
            if kept_from_server(&context, &raw) {
                continue;
            }
            match route_intellij_input(raw) {
                IntellijInput::Forward(raw) => {
                    if !write_to_jdtls(&context.writer, &raw) {
                        break;
                    }
                }
                IntellijInput::Respond(response) => {
                    context.output.send_value(&response);
                }
                IntellijInput::Drop => {}
            }
            continue;
        }
        let raw = if raw_has_id(&raw) {
            rewrite_request_uri(raw)
        } else {
            raw
        };
        if route_zed_message(&context, &raw) == InputRoute::Forward
            && !write_to_jdtls(&context.writer, &raw)
        {
            break;
        }
    }
    context.alive.store(false, Ordering::Relaxed);
}

/// Whether a raw editor message answers a request of the proxy (to create a
/// progress, to show a document), which the server must not see.
fn answers_proxy_request(raw: &[u8]) -> bool {
    contains_subslice(raw, OWNED_ID_MARKER.as_bytes())
        && parse_lsp_content(raw).is_some_and(|message| {
            message.get("method").is_none()
                && message["id"]
                    .as_str()
                    .is_some_and(|id| id.contains(OWNED_ID_MARKER))
        })
}

/// IntelliJ mode: whether an editor message ends in the proxy, so the server
/// must not see it. Of a request the server answers, the proxy keeps what
/// it rewrites the answer with.
fn kept_from_server(context: &StdinContext, raw: &[u8]) -> bool {
    if answers_proxy_request(raw) {
        return true;
    }
    // Parsed at most once, by the first feature that needs the JSON.
    let incoming = Incoming::new(raw);
    if answered_by_proxy(context, &incoming) {
        return true;
    }
    if let Some(resolves) = &context.resolves {
        resolves.remember(&incoming);
    }
    if let Some(parentheses) = &context.parentheses {
        parentheses.remember(&incoming);
    }
    false
}

/// IntelliJ mode: whether one of the proxy's own completion providers
/// answers this editor message, so the server must not see it. Java files
/// come first: their Javadoc completion starts at a trigger character only
/// the proxy asked for, which is otherwise answered with nothing.
fn answered_by_proxy(context: &StdinContext, incoming: &Incoming) -> bool {
    let spring = context.spring.as_ref();
    let maven = context.maven.as_ref();
    let java = context.java.as_ref();
    java.is_some_and(|java| java.handle(incoming))
        || context
            .triggers
            .answer_unrequested(incoming, &context.output)
        || spring.is_some_and(|spring| spring.handle(incoming))
        || maven.is_some_and(|maven| maven.handle(incoming))
}

fn route_zed_message(context: &StdinContext, raw: &[u8]) -> InputRoute {
    let has_id = raw_has_id(raw);
    let has_decompiled_file = contains_subslice(raw, DECOMPILED_DIR.as_bytes());
    let has_library_file = contains_subslice(raw, LIBRARY_SOURCES_DIR.as_bytes());
    if !has_id
        && !has_decompiled_file
        && !has_library_file
        && !contains_subslice(raw, b"$/cancelRequest")
    {
        return InputRoute::Forward;
    }
    let Some(message) = parse_lsp_content(raw) else {
        return InputRoute::Forward;
    };
    // Decompiled sources only exist as navigation targets: JDTLS must not
    // see their didOpen/didChange/didSave/didClose.
    if has_decompiled_file
        && navigation_cache::is_lifecycle_notification_in(&message, DECOMPILED_DIR)
    {
        return InputRoute::Consumed;
    }
    // Library sources extracted for the IntelliJ server are another server's
    // cache.
    if has_library_file {
        match navigation_cache::route_foreign(&message, LIBRARY_SOURCES_DIR) {
            Some(Foreign::Drop) => return InputRoute::Consumed,
            Some(Foreign::Respond(response)) => {
                context.output.send_value(&response);
                return InputRoute::Consumed;
            }
            None => {}
        }
    }
    if message.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
        return route_zed_cancellation(context, &message);
    }
    if has_id {
        track_zed_request(context, &message);
    }
    InputRoute::Forward
}

/// Rewrite `file://` document URIs that point at a cached decompiled source
/// file back to their original `jdt://` URI before forwarding to JDTLS. This is
/// what makes further navigation *inside* a decompiled class work.
fn rewrite_request_uri(raw: Vec<u8>) -> Vec<u8> {
    if !contains_subslice(&raw, DECOMPILED_DIR.as_bytes()) {
        return raw;
    }
    let Some(mut message) = parse_lsp_content(&raw) else {
        return raw;
    };
    let Some(file_uri) = message
        .pointer("/params/textDocument/uri")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return raw;
    };
    let Some(path) = file_uri_to_path(&file_uri) else {
        return raw;
    };
    let Some(jdt_uri) = decompile::jdt_uri_for_cached_file(&path) else {
        return raw;
    };

    *message.pointer_mut("/params/textDocument/uri").unwrap() = Value::String(jdt_uri);
    encode_lsp(&message).into_bytes()
}

fn route_zed_cancellation(context: &StdinContext, message: &Value) -> InputRoute {
    let Some(id) = message.pointer("/params/id") else {
        return InputRoute::Forward;
    };
    let already_suppressed = context.suppressed.lock().unwrap().contains(id);
    let (tracked, active_token) =
        take_request_for_cancellation(&context.tracked, &context.active, id);
    if let Some(request) = tracked {
        clear_latest_workspace(&context.latest_workspace, request.token);
    }
    let handled_locally = active_token.is_some();
    if let Some(token) = active_token {
        clear_latest_workspace(&context.latest_workspace, token);
        context.decompile.cancel(token);
        context.output.send_value(&request_canceled(id));
    }

    if handled_locally || already_suppressed {
        InputRoute::Consumed
    } else {
        InputRoute::Forward
    }
}

fn track_zed_request(context: &StdinContext, message: &Value) {
    let token = context.jobs.fetch_add(1, Ordering::Relaxed);
    let Some((id, request)) = tracked_request_for(message, token) else {
        return;
    };
    if request.method == "workspace/symbol" {
        supersede_workspace_job(context, token);
    }

    let (previous, active_token) = {
        let mut tracked = context.tracked.lock().unwrap();
        let mut active = context.active.lock().unwrap();
        let previous = tracked.insert(id.clone(), request);
        let active_token = active.remove(&id);
        (previous, active_token)
    };
    if let Some(previous) = previous {
        clear_latest_workspace(&context.latest_workspace, previous.token);
    }
    if let Some(active_token) = active_token {
        context.decompile.cancel(active_token);
    }
}

fn supersede_workspace_job(context: &StdinContext, token: u64) {
    let previous = context.latest_workspace.lock().unwrap().replace(token);
    let Some(previous) = previous else {
        return;
    };
    let (suppressed, active) = retire_request_token(&context.tracked, &context.active, previous);
    if let Some(id) = suppressed {
        context.suppressed.lock().unwrap().insert(id.clone());
        send_cancel(&context.writer, &id);
    }
    if active {
        context.decompile.cancel(previous);
    }
}

fn write_to_jdtls(writer: &SharedWriter, raw: &[u8]) -> bool {
    let mut writer = writer.lock().unwrap();
    writer.write_all(raw).is_ok() && writer.flush().is_ok()
}

fn run_jdtls_output(reader: impl io::Read, context: StdoutContext) {
    let mut reader = LspReader::new(BufReader::new(reader));
    while let Ok(Some(raw)) = reader.read_message() {
        match route_jdtls_message(&context, raw) {
            OutputRoute::Raw(raw) => {
                context.output.send_raw(raw);
            }
            OutputRoute::Value(message) => {
                context.output.send_value(&message);
            }
            OutputRoute::Consumed => {}
        }
    }
    context.alive.store(false, Ordering::Relaxed);
}

fn route_jdtls_message(context: &StdoutContext, raw: Vec<u8>) -> OutputRoute {
    if server_mode() == ServerMode::Intellij {
        return route_intellij_output(context, raw);
    }
    // Notifications cannot be responses that the proxy needs to intercept.
    if !raw_has_id(&raw) {
        return OutputRoute::Raw(raw);
    }
    let Some(message) = parse_lsp_content(&raw) else {
        return OutputRoute::Raw(raw);
    };
    let Some(message) = context.pending.route(message) else {
        return OutputRoute::Consumed;
    };
    if message
        .get("id")
        .is_some_and(|id| context.suppressed.lock().unwrap().take(id))
    {
        return OutputRoute::Consumed;
    }
    if message.get("method").is_some() {
        return OutputRoute::Raw(raw);
    }
    let Some(id) = message.get("id").cloned() else {
        return OutputRoute::Raw(raw);
    };
    let request = context.tracked.lock().unwrap().get(&id).cloned();
    let Some(request) = request else {
        return OutputRoute::Raw(raw);
    };

    route_tracked_response(context, raw, message, id, request)
}

fn route_tracked_response(
    context: &StdoutContext,
    raw: Vec<u8>,
    mut message: Value,
    id: Value,
    request: TrackedRequest,
) -> OutputRoute {
    if let Some(fallback) = completion_resolve_fallback(&message, &request) {
        remove_tracked_request(&context.tracked, &id, request.token);
        if should_log_completion_fallback() {
            lsp_warn!(
                "JDTLS completion resolution failed with -32603; \
                 using the unresolved item, so documentation, imports, \
                 commands, or additional edits may be missing"
            );
        }
        return OutputRoute::Value(fallback);
    }
    if message.get("error").is_some() {
        remove_tracked_request(&context.tracked, &id, request.token);
        clear_latest_workspace(&context.latest_workspace, request.token);
        return OutputRoute::Raw(raw);
    }
    if request.rewrite == RewriteKind::Completion {
        remove_tracked_request(&context.tracked, &id, request.token);
        process_completions(&mut message);
        return OutputRoute::Value(message);
    }

    queue_rewrite_response(context, raw, message, id, request)
}

fn queue_rewrite_response(
    context: &StdoutContext,
    raw: Vec<u8>,
    message: Value,
    id: Value,
    request: TrackedRequest,
) -> OutputRoute {
    let sanitize_completion = request.method == "completionItem/resolve";
    let mode = match request.rewrite {
        RewriteKind::Locations => RewriteMode::Locations,
        RewriteKind::Documentation => RewriteMode::Strings,
        RewriteKind::Completion => unreachable!(),
    };
    let priority = if request.method == "workspace/symbol" {
        Priority::Bulk
    } else {
        Priority::Interactive
    };
    let deadline = std::time::Instant::now() + rewrite_timeout(&request.method);
    let workspace_job = (request.method == "workspace/symbol")
        .then(|| (Arc::clone(&context.latest_workspace), request.token));
    if !activate_rewrite(&context.tracked, &context.active, &id, request.token) {
        return OutputRoute::Raw(raw);
    }
    if context.decompile.is_canceled(request.token) {
        context.active.lock().unwrap().remove(&id);
        context.decompile.consume_cancellation(request.token);
        clear_latest_workspace(&context.latest_workspace, request.token);
        return OutputRoute::Consumed;
    }

    let token = request.token;
    let output = context.output.clone();
    let active = Arc::clone(&context.active);
    let completion_coordinator = context.decompile.clone();
    let job = RewriteJob {
        token,
        message,
        mode,
        priority,
        deadline,
        complete: Box::new(move |mut message| {
            if sanitize_completion {
                sanitize_resolved_completion(&mut message);
            }
            let owns_response = active.lock().unwrap().remove(&id) == Some(token);
            completion_coordinator.consume_cancellation(token);
            if owns_response {
                output.send_value(&message);
            }
            if let Some((latest, token)) = workspace_job {
                clear_latest_workspace(&latest, token);
            }
        }),
    };
    if let Err(job) = context.decompile.submit(job) {
        let RewriteJob {
            message, complete, ..
        } = job;
        complete(message);
    }
    OutputRoute::Consumed
}

// --- IntelliJ mode ---

/// What to do with an editor message in IntelliJ mode.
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
    if let Some(route) = route_import_progress(context, &raw) {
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
    let declares_triggers = completion_triggers::may_declare(&raw);
    let declares_commands = related_tests::may_declare(&raw);
    let todo = context.todo.as_ref().filter(|todo| todo.may_concern(&raw));
    let is_plain = !has_id
        && !has_jar_uri
        && !has_nav_link
        && !has_completions
        && !has_parameter_names
        && !may_resolve
        && !may_lose_parentheses;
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
    changed |= has_completions && completions::demote_unlikely_types(&mut message);
    // Before the parameter names: a method that loses its parentheses gets
    // none.
    changed |= may_lose_parentheses && context.parentheses.remove_from(&mut message);
    changed |= has_parameter_names && argument_placeholders::add_to(&mut message);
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

// --- Utilities ---

fn clear_latest_workspace(latest: &Mutex<Option<u64>>, token: u64) {
    let mut latest = latest.lock().unwrap();
    if *latest == Some(token) {
        *latest = None;
    }
}

fn request_canceled(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32800,
            "message": "Request cancelled."
        }
    })
}

fn take_request_for_cancellation(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    id: &Value,
) -> (Option<TrackedRequest>, Option<u64>) {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    (tracked.remove(id), active.remove(id))
}

fn retire_request_token(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    token: u64,
) -> (Option<Value>, bool) {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    let tracked_id = tracked
        .iter()
        .find_map(|(id, request)| (request.token == token).then(|| id.clone()));
    if let Some(id) = &tracked_id {
        tracked.remove(id);
    }
    let active_id = active
        .iter()
        .find_map(|(id, active_token)| (*active_token == token).then(|| id.clone()));
    if let Some(id) = &active_id {
        active.remove(id);
    }
    (tracked_id, active_id.is_some())
}

fn activate_rewrite(
    tracked: &Mutex<HashMap<Value, TrackedRequest>>,
    active: &Mutex<HashMap<Value, u64>>,
    id: &Value,
    token: u64,
) -> bool {
    let mut tracked = tracked.lock().unwrap();
    let mut active = active.lock().unwrap();
    if tracked.get(id).map(|request| request.token) != Some(token) {
        return false;
    }
    tracked.remove(id);
    active.insert(id.clone(), token);
    true
}

fn remove_tracked_request(tracked: &Mutex<HashMap<Value, TrackedRequest>>, id: &Value, token: u64) {
    let mut tracked = tracked.lock().unwrap();
    if tracked.get(id).map(|request| request.token) == Some(token) {
        tracked.remove(id);
    }
}

fn should_log_completion_fallback() -> bool {
    static LAST_WARNING: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    let now = std::time::Instant::now();
    let mut last = LAST_WARNING
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap();
    if last
        .is_some_and(|previous| now.duration_since(previous) < std::time::Duration::from_secs(60))
    {
        return false;
    }
    *last = Some(now);
    true
}

fn tracked_request_for(msg: &Value, token: u64) -> Option<(Value, TrackedRequest)> {
    let method = msg.get("method")?.as_str()?;
    let id = msg.get("id")?.clone();
    let rewrite = match method {
        "textDocument/completion" => RewriteKind::Completion,
        "textDocument/definition"
        | "textDocument/declaration"
        | "textDocument/typeDefinition"
        | "textDocument/implementation"
        | "textDocument/references"
        | "textDocument/prepareCallHierarchy"
        | "callHierarchy/incomingCalls"
        | "callHierarchy/outgoingCalls"
        | "textDocument/prepareTypeHierarchy"
        | "typeHierarchy/supertypes"
        | "typeHierarchy/subtypes"
        | "workspace/symbol" => RewriteKind::Locations,
        "textDocument/hover" | "textDocument/signatureHelp" | "completionItem/resolve" => {
            RewriteKind::Documentation
        }
        _ => return None,
    };

    let original_params = if method == "completionItem/resolve" {
        msg.get("params")
            .filter(|params| params.is_object())
            .cloned()
    } else {
        None
    };

    Some((
        id,
        TrackedRequest::new(token, method, rewrite, original_params),
    ))
}

fn completion_resolve_fallback(message: &Value, request: &TrackedRequest) -> Option<Value> {
    if request.method != "completionItem/resolve"
        || message.pointer("/error/code").and_then(Value::as_i64) != Some(-32603)
    {
        return None;
    }
    let item = request.original_params.as_ref()?;
    Some(json!({
        "jsonrpc": "2.0",
        "id": message.get("id")?.clone(),
        "result": item,
    }))
}

fn rewrite_timeout(method: &str) -> std::time::Duration {
    match method {
        "textDocument/hover" | "textDocument/signatureHelp" | "completionItem/resolve" => {
            std::time::Duration::from_millis(500)
        }
        "workspace/symbol" => std::time::Duration::from_secs(1),
        _ => std::time::Duration::from_secs(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct RoutingFixture {
        writer: SharedWriter,
        alive: Arc<AtomicBool>,
        jobs: Arc<AtomicU64>,
        pending: Arc<PendingResponses>,
        tracked: TrackedRequests,
        active: ActiveRewrites,
        suppressed: SharedSuppressedResponses,
        latest_workspace: LatestWorkspaceJob,
        decompile: DecompileCoordinator,
        output: Output,
        resolves: PendingResolves,
        parentheses: ExistingParentheses,
    }

    impl RoutingFixture {
        fn new() -> Self {
            let writer: SharedWriter = Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));
            let pending = Arc::new(PendingResponses::new());
            let decompile = DecompileCoordinator::new(
                Arc::clone(&writer),
                Arc::clone(&pending),
                "routing-test-".to_string(),
            );
            Self {
                writer,
                alive: Arc::new(AtomicBool::new(true)),
                jobs: Arc::new(AtomicU64::new(1)),
                pending,
                tracked: Arc::new(Mutex::new(HashMap::new())),
                active: Arc::new(Mutex::new(HashMap::new())),
                suppressed: Arc::new(Mutex::new(SuppressedResponses::default())),
                latest_workspace: Arc::new(Mutex::new(None)),
                decompile,
                output: Output::start(),
                resolves: PendingResolves::default(),
                parentheses: ExistingParentheses::default(),
            }
        }

        fn stdin_context(&self) -> StdinContext {
            StdinContext {
                writer: Arc::clone(&self.writer),
                alive: Arc::clone(&self.alive),
                tracked: Arc::clone(&self.tracked),
                active: Arc::clone(&self.active),
                jobs: Arc::clone(&self.jobs),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
                suppressed: Arc::clone(&self.suppressed),
                latest_workspace: Arc::clone(&self.latest_workspace),
                spring: None,
                maven: None,
                java: None,
                triggers: AddedTriggers::default(),
                resolves: Some(self.resolves.clone()),
                parentheses: Some(self.parentheses.clone()),
            }
        }

        fn stdout_context(&self) -> StdoutContext {
            StdoutContext {
                pending: Arc::clone(&self.pending),
                alive: Arc::clone(&self.alive),
                tracked: Arc::clone(&self.tracked),
                active: Arc::clone(&self.active),
                decompile: self.decompile.clone(),
                output: self.output.clone(),
                suppressed: Arc::clone(&self.suppressed),
                latest_workspace: Arc::clone(&self.latest_workspace),
                library: None,
                triggers: AddedTriggers::default(),
                todo: None,
                import: None,
                method_arguments: MethodArguments::default(),
                resolves: self.resolves.clone(),
                parentheses: self.parentheses.clone(),
            }
        }
    }

    impl Drop for RoutingFixture {
        fn drop(&mut self) {
            self.decompile.shutdown();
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

    #[cfg(unix)]
    #[test]
    fn processes_left_in_the_servers_group_are_stopped() {
        use std::{io::BufRead, os::unix::process::CommandExt};

        // A server that starts a helper and is then killed, as the proxy
        // kills it when the editor is gone.
        let mut server = Command::new("sh")
            .args(["-c", "sleep 60 & echo started; wait"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut started = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut started)
            .unwrap();
        server.kill().unwrap();
        server.wait().unwrap();
        let group = server.id() as libc::pid_t;
        let group_exists = || unsafe { libc::killpg(group, 0) } == 0;
        assert!(group_exists(), "the helper outlives the server");

        stop_process_group(server.id());
        assert!(!group_exists());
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
            json!(["start_debug_server", related_tests::OPEN_COMMAND])
        );
    }

    #[test]
    fn only_answers_to_the_proxys_requests_are_held_back() {
        let progress = json!({ "jsonrpc": "2.0", "id": "abc-proxy-progress-1", "result": null });
        assert!(answers_proxy_request(&frame(&progress)));
        let shown =
            json!({ "jsonrpc": "2.0", "id": "abc-proxy-show-2", "result": { "success": true } });
        assert!(answers_proxy_request(&frame(&shown)));
        let request = json!({ "jsonrpc": "2.0", "id": 4, "method": "x", "params": "-proxy-" });
        assert!(!answers_proxy_request(&frame(&request)));
        let other = json!({ "jsonrpc": "2.0", "id": 4, "result": "-proxy-" });
        assert!(!answers_proxy_request(&frame(&other)));
    }

    #[test]
    fn stdin_router_tracks_requests_and_forwards_cancellation_before_rewrite() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/definition",
            "params": {}
        });

        assert_eq!(
            route_zed_message(&context, &frame(&request)),
            InputRoute::Forward
        );
        assert_eq!(
            fixture.tracked.lock().unwrap().get(&json!(7)),
            Some(&TrackedRequest::new(
                1,
                "textDocument/definition",
                RewriteKind::Locations,
                None
            ))
        );

        let cancellation = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": 7 }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&cancellation)),
            InputRoute::Forward
        );
        assert!(fixture.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn rewrites_decompiled_file_request_uri() {
        let dir = std::env::temp_dir().join("jdtls_decompiled/rewrite-test");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("String.java");
        fs::write(&target, "class String {}").unwrap();
        fs::write(
            format!("{}.jdt-uri", target.display()),
            "jdt://contents/java.base/java.lang/String.class",
        )
        .unwrap();

        let file_uri = proxy_common::path_to_file_uri(&target);
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/definition",
            "params": {
                "textDocument": { "uri": file_uri },
                "position": { "line": 0, "character": 0 }
            }
        });

        let rewritten = rewrite_request_uri(frame(&request));
        let parsed = parse_lsp_content(&rewritten).unwrap();
        assert_eq!(
            parsed["params"]["textDocument"]["uri"],
            json!("jdt://contents/java.base/java.lang/String.class")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn suppresses_decompiled_document_notifications() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": "file:///tmp/jdtls_decompiled/session_x/uri_y/String.java"
                }
            }
        });

        assert_eq!(
            route_zed_message(&context, &frame(&notification)),
            InputRoute::Consumed
        );
    }

    #[test]
    fn jdtls_never_sees_intellij_library_sources() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdin_context();
        let uri = "file:///work/intellij_library_sources/k/java.base/java/lang/String.java";
        let did_open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "languageId": "java", "version": 1, "text": "" } }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&did_open)),
            InputRoute::Consumed
        );

        let hover = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/hover",
            "params": { "textDocument": { "uri": uri }, "position": { "line": 0, "character": 0 } }
        });
        assert_eq!(
            route_zed_message(&context, &frame(&hover)),
            InputRoute::Consumed
        );
        assert!(fixture.tracked.lock().unwrap().is_empty());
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
            parentheses: Some(parentheses.clone()),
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

    #[test]
    fn stdout_router_returns_processed_completion_values() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        fixture.tracked.lock().unwrap().insert(
            json!(9),
            TrackedRequest::new(1, "textDocument/completion", RewriteKind::Completion, None),
        );
        let response = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": [{
                "kind": 15,
                "textEditText": "$TM_SELECTED_TEXT.field"
            }]
        });

        assert_eq!(
            route_jdtls_message(&context, frame(&response)),
            OutputRoute::Value(json!({
                "jsonrpc": "2.0",
                "id": 9,
                "result": [{
                    "kind": 15,
                    "textEditText": ".field"
                }]
            }))
        );
        assert!(fixture.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn stdout_router_consumes_pending_and_suppressed_responses() {
        let fixture = RoutingFixture::new();
        let context = fixture.stdout_context();
        let pending_id = json!("proxy-request");
        let receiver = fixture.pending.register(pending_id.clone());
        let pending_response = json!({ "jsonrpc": "2.0", "id": pending_id, "result": "ok" });

        assert_eq!(
            route_jdtls_message(&context, frame(&pending_response)),
            OutputRoute::Consumed
        );
        assert_eq!(receiver.recv().unwrap(), pending_response);

        let suppressed_id = json!("superseded-request");
        fixture
            .suppressed
            .lock()
            .unwrap()
            .insert(suppressed_id.clone());
        let suppressed_response = json!({ "jsonrpc": "2.0", "id": suppressed_id, "result": null });
        assert_eq!(
            route_jdtls_message(&context, frame(&suppressed_response)),
            OutputRoute::Consumed
        );
        assert!(!fixture
            .suppressed
            .lock()
            .unwrap()
            .contains(&json!("superseded-request")));
    }

    #[test]
    fn stdio_routers_preserve_unhandled_raw_frames() {
        let fixture = RoutingFixture::new();
        let stdin_context = fixture.stdin_context();
        let stdout_context = fixture.stdout_context();
        let malformed = b"Content-Length: 6\r\n\r\n{\"id\":".to_vec();

        assert_eq!(
            route_zed_message(&stdin_context, &malformed),
            InputRoute::Forward
        );
        assert_eq!(
            route_jdtls_message(&stdout_context, malformed.clone()),
            OutputRoute::Raw(malformed)
        );
    }

    #[test]
    fn tracks_location_response_methods() {
        let methods = [
            "textDocument/definition",
            "textDocument/declaration",
            "textDocument/typeDefinition",
            "textDocument/implementation",
            "textDocument/references",
            "textDocument/prepareCallHierarchy",
            "callHierarchy/incomingCalls",
            "callHierarchy/outgoingCalls",
            "textDocument/prepareTypeHierarchy",
            "typeHierarchy/supertypes",
            "typeHierarchy/subtypes",
            "workspace/symbol",
        ];

        for method in methods {
            let request = json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": method,
                "params": {}
            });

            assert_eq!(
                tracked_request_for(&request, 42),
                Some((
                    json!(7),
                    TrackedRequest::new(42, method, RewriteKind::Locations, None)
                )),
                "{method} should rewrite location URIs"
            );
        }
    }

    #[test]
    fn tracks_completion_resolve_documentation() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": "resolve-1",
            "method": "completionItem/resolve",
            "params": { "label": "String" }
        });

        assert_eq!(
            tracked_request_for(&request, 43),
            Some((
                json!("resolve-1"),
                TrackedRequest::new(
                    43,
                    "completionItem/resolve",
                    RewriteKind::Documentation,
                    Some(json!({ "label": "String" }))
                )
            ))
        );
    }

    #[test]
    fn ignores_untracked_requests_and_notifications() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "textDocument/rename",
            "params": {}
        });
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {}
        });

        assert_eq!(tracked_request_for(&request, 1), None);
        assert_eq!(tracked_request_for(&notification, 2), None);
    }

    #[test]
    fn tracks_completion_responses_by_method() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "textDocument/completion",
            "params": {}
        });

        assert_eq!(
            tracked_request_for(&request, 44),
            Some((
                json!(9),
                TrackedRequest::new(44, "textDocument/completion", RewriteKind::Completion, None)
            ))
        );
    }

    #[test]
    fn activating_rewrite_moves_request_atomically() {
        let id = json!(9);
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(44, "textDocument/definition", RewriteKind::Locations, None),
        )]));
        let active = Mutex::new(HashMap::new());

        assert!(activate_rewrite(&tracked, &active, &id, 44));
        assert!(tracked.lock().unwrap().is_empty());
        assert_eq!(active.lock().unwrap().get(&id), Some(&44));
    }

    #[test]
    fn retiring_tracked_request_returns_id_for_late_suppression() {
        let id = json!("workspace-1");
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(45, "workspace/symbol", RewriteKind::Locations, None),
        )]));
        let active = Mutex::new(HashMap::new());

        assert_eq!(
            retire_request_token(&tracked, &active, 45),
            (Some(id), false)
        );
        assert!(tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn suppressed_response_ids_remain_owned_until_the_response_arrives() {
        let mut suppressed = SuppressedResponses::default();
        for id in 0..=1024 {
            suppressed.insert(json!(id));
        }

        assert!(suppressed.contains(&json!(0)));
        assert!(suppressed.take(&json!(0)));
        assert!(!suppressed.contains(&json!(0)));
        assert!(suppressed.take(&json!(1024)));
    }

    #[test]
    fn cancellation_response_preserves_request_id() {
        assert_eq!(
            request_canceled(&json!("request-1")),
            json!({
                "jsonrpc": "2.0",
                "id": "request-1",
                "error": {
                    "code": -32800,
                    "message": "Request cancelled."
                }
            })
        );
    }

    #[test]
    fn cancellation_removes_unanswered_tracking_state() {
        let id = json!("hover-1");
        let tracked = Mutex::new(HashMap::from([(
            id.clone(),
            TrackedRequest::new(46, "textDocument/hover", RewriteKind::Documentation, None),
        )]));
        let active = Mutex::new(HashMap::new());

        let (request, active_token) = take_request_for_cancellation(&tracked, &active, &id);

        assert_eq!(request.map(|request| request.token), Some(46));
        assert_eq!(active_token, None);
        assert!(tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn falls_back_only_for_internal_completion_resolve_errors() {
        let request = TrackedRequest::new(
            1,
            "completionItem/resolve",
            RewriteKind::Documentation,
            Some(json!({ "label": "value", "kind": 6 })),
        );
        let internal = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32603, "message": "Invalid completion proposal" }
        });
        let canceled = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32800, "message": "Request cancelled" }
        });

        assert_eq!(
            completion_resolve_fallback(&internal, &request),
            Some(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "result": { "label": "value", "kind": 6 }
            }))
        );
        assert_eq!(completion_resolve_fallback(&canceled, &request), None);
    }

    #[test]
    fn malformed_completion_resolve_params_do_not_fallback() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "completionItem/resolve",
            "params": null
        });
        let (_, tracked) = tracked_request_for(&request, 1).unwrap();
        let error = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": { "code": -32603, "message": "Internal error" }
        });

        assert_eq!(completion_resolve_fallback(&error, &tracked), None);
    }

    #[test]
    fn proxy_port_file_works_for_long_workdir() {
        let temp = std::env::temp_dir().join("java-proxy-long-path-test");
        let _ = fs::remove_dir_all(&temp);
        let long_workspace = temp.join("a".repeat(200));
        fs::create_dir_all(&long_workspace).unwrap();

        let port_file = long_workspace
            .join("proxy")
            .join(ServerMode::Intellij.port_file_name(&long_workspace.to_string_lossy()));

        fs::create_dir_all(port_file.parent().unwrap()).unwrap();
        fs::write(&port_file, "3000").unwrap();

        assert!(port_file.file_name().unwrap().len() <= 255);
    }
}
