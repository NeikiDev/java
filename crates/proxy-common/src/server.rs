//! The language server behind a proxy: starting it, the threads that carry
//! its messages, and stopping it. Each proxy brings its own message routers;
//! the rest is the same for every server.

use std::{
    fs,
    io::{self, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{self, Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde_json::Value;

use crate::{contract::sha1_hex, lsp_error, lsp_info, output::Output, LspReader};

/// The server's stdin, shared by the editor's thread and the proxy's own
/// requests.
pub type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Part of every proxy-owned request id (`<proxy id>-proxy-<kind>-<n>`).
pub const OWNED_ID_MARKER: &str = "-proxy-";

/// How often the main thread looks at the server process when nothing woke
/// it. The stdio threads wake it as soon as either side of the transport
/// closes, so this only bounds how late a failed write to the editor is
/// noticed. Kept long so an idle proxy does not wake the CPU 20 times a
/// second.
const EXIT_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// What a proxy is started with: `<program> <workdir> <bin> [args...]`, in
/// the worktree as its current directory.
pub struct Launch {
    /// The extension's work directory, where the port file goes.
    pub workdir: String,
    /// The server to start, and its arguments.
    pub bin: String,
    pub args: Vec<String>,
    /// The worktree the server works on.
    pub workspace: String,
    /// Names this proxy: the SHA-1 of the worktree path.
    pub proxy_id: String,
}

impl Launch {
    /// The launch from the command line, logged; exits with a usage line
    /// when the server is missing.
    pub fn from_args(program: &str) -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.len() < 2 {
            eprintln!("Usage: {program} <workdir> <bin> [args...]");
            lsp_error!("Usage: {program} <workdir> <bin> [args...]");
            process::exit(1);
        }
        let workspace = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let launch = Self {
            workdir: args[0].clone(),
            bin: args[1].clone(),
            args: args[2..].to_vec(),
            proxy_id: sha1_hex(workspace.trim_end_matches('/')),
            workspace,
        };
        lsp_info!(
            "{program} starting: bin={}, workdir={}",
            launch.bin,
            launch.workdir
        );
        launch
    }

    /// The prefix of the ids of the proxy's own requests to the server.
    pub fn owned_id_prefix(&self) -> String {
        format!("{}{OWNED_ID_MARKER}", self.proxy_id)
    }
}

/// Start the server with piped stdin and stdout (through the shell on
/// Windows for `.bat`/`.cmd` files). With `own_process_group` (Unix), the
/// programs it starts join its group, so they can be stopped with it.
/// Exits when the server cannot be started.
pub fn spawn_server(launch: &Launch, own_process_group: bool) -> Child {
    let bin = &launch.bin;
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
    cmd.args(&launch.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(unix)]
    if own_process_group {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    #[cfg(not(unix))]
    let _ = own_process_group;
    cmd.spawn().unwrap_or_else(|e| {
        eprintln!("Failed to spawn {bin}: {e}");
        lsp_error!("Failed to spawn {bin}: {e}");
        process::exit(1);
    })
}

/// The server's stdin, to share between threads.
pub fn shared_stdin(child: &mut Child) -> SharedWriter {
    Arc::new(Mutex::new(Box::new(child.stdin.take().unwrap())))
}

/// Write one framed message to the server; `false` once it is gone.
pub fn write_to_server(writer: &SharedWriter, raw: &[u8]) -> bool {
    let mut writer = writer.lock().unwrap();
    writer.write_all(raw).is_ok() && writer.flush().is_ok()
}

/// The file under `<workdir>/proxy/` that tells the extension the port of
/// this proxy's side channel (see [`crate::contract::ServerMode::port_file_name`]).
pub struct PortFile(PathBuf);

impl PortFile {
    /// Listen on a loopback port and publish it.
    pub fn publish(workdir: &str, file_name: &str) -> (TcpListener, Self) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let path = Path::new(workdir).join("proxy").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, port.to_string()).unwrap();
        lsp_info!("HTTP server listening on 127.0.0.1:{port}");
        (listener, Self(path))
    }

    /// Take the port back when the proxy ends.
    pub fn remove(self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Answer the extension's requests on `listener` until the proxy ends, one
/// thread per connection.
pub fn serve_side_channel(
    listener: TcpListener,
    alive: Arc<AtomicBool>,
    answer: impl Fn(std::net::TcpStream) + Clone + Send + 'static,
) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            if !alive.load(Ordering::Relaxed) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let answer = answer.clone();
            thread::spawn(move || answer(stream));
        }
    });
}

/// Where a server message goes after the proxy looked at it.
#[derive(Debug, PartialEq)]
pub enum OutputRoute {
    /// To the editor as it is.
    Raw(Vec<u8>),
    /// To the editor, changed.
    Value(Value),
    /// Nowhere (yet): the proxy answered it or sends it later.
    Consumed,
}

/// Read the editor's messages from stdin until it closes or `handle` returns
/// `false`, then mark the transport as gone.
pub fn run_editor_input(alive: &AtomicBool, mut handle: impl FnMut(Vec<u8>) -> bool) {
    let stdin = io::stdin().lock();
    let mut reader = LspReader::new(BufReader::new(stdin));
    while alive.load(Ordering::Relaxed) {
        let raw = match reader.read_message() {
            Ok(Some(raw)) => raw,
            Ok(None) | Err(_) => break,
        };
        if !handle(raw) {
            break;
        }
    }
    alive.store(false, Ordering::Relaxed);
}

/// Pass the server's messages through `route` to the editor until the
/// server's stdout closes, then mark the transport as gone.
pub fn run_server_output(
    reader: impl io::Read,
    alive: &AtomicBool,
    output: &Output,
    mut route: impl FnMut(Vec<u8>) -> OutputRoute,
) {
    let mut reader = LspReader::new(BufReader::new(reader));
    while let Ok(Some(raw)) = reader.read_message() {
        match route(raw) {
            OutputRoute::Raw(raw) => {
                output.send_raw(raw);
            }
            OutputRoute::Value(message) => {
                output.send_value(&message);
            }
            OutputRoute::Consumed => {}
        }
    }
    alive.store(false, Ordering::Relaxed);
}

/// Wait for the server to exit, woken by the stdio threads (they unpark the
/// calling thread when they end). When the editor goes away first, call
/// `editor_gone` while the server still runs, then stop the server.
pub fn wait_for_exit(
    child: &mut Child,
    alive: &AtomicBool,
    output: &Output,
    editor_gone: impl FnOnce(),
) -> io::Result<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if alive.load(Ordering::Relaxed) && !output.failed() => {
                thread::park_timeout(EXIT_CHECK_INTERVAL);
            }
            Ok(None) => {
                editor_gone();
                kill_server(child);
                break child.wait();
            }
            Err(error) => break Err(error),
        }
    }
}

/// Stop the server, with the processes it started where the platform allows.
pub fn kill_server(child: &mut Child) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/pid", &child.id().to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::ServerMode;

    #[test]
    fn proxy_port_file_works_for_long_workdir() {
        let temp = std::env::temp_dir().join("java-proxy-long-path-test");
        let _ = fs::remove_dir_all(&temp);
        let long_workspace = temp.join("a".repeat(200));
        fs::create_dir_all(&long_workspace).unwrap();

        let file_name = ServerMode::Intellij.port_file_name(&long_workspace.to_string_lossy());
        let (_listener, port_file) =
            PortFile::publish(&long_workspace.to_string_lossy(), &file_name);

        assert!(port_file.0.file_name().unwrap().len() <= 255);
        assert!(port_file.0.is_file());
        port_file.remove();
        let _ = fs::remove_dir_all(&temp);
    }
}
