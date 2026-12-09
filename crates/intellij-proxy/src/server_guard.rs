//! Keeps the IntelliJ server from outliving its proxy (Unix).
//!
//! The server runs in its own process group, so the programs it starts can
//! be stopped with it. That also means it does not stop when the proxy is
//! killed: Zed kills the proxy with SIGKILL when the server does not answer
//! `shutdown` within 5 seconds, which is common while it indexes. The server
//! then kept running for minutes and held its instance directory, so the
//! next start failed with "Another language server already uses the
//! instance directory".
//!
//! Two things prevent that:
//!
//! - A [`Guard`]: a second copy of the proxy binary that only waits for the
//!   proxy to go away. When the proxy exits without releasing it (it was
//!   killed), the guard stops the server's process group.
//! - A [`ServerRecord`]: a file naming the server of a worktree. A new proxy
//!   reads it before it starts its server and stops a previous server that
//!   lost its proxy (for example one left by an older proxy), or waits for
//!   one that is still shutting down.

use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{lsp_info, lsp_warn};

/// Set on the guard process: the process group it stops when the proxy is
/// gone. The proxy's `main` runs [`watch`] when it is set.
pub const GUARD_GROUP_ENV: &str = "INTELLIJ_LSP_PROXY_GUARD_GROUP";

/// The byte the proxy sends its guard when it stopped the server itself.
const RELEASE: u8 = b'r';

/// How long processes left in the server's group get to exit after SIGTERM.
pub const GROUP_TERM_GRACE: Duration = Duration::from_secs(5);

/// How long a new proxy waits for the previous server of its worktree while
/// that server's proxy still runs (it is shutting down). The old proxy
/// stops its group within [`GROUP_TERM_GRACE`] after the server exits.
const PREVIOUS_SERVER_WAIT: Duration = Duration::from_secs(15);

/// How often a wait checks whether processes are gone.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Stop what is left of a process group: SIGTERM first, so a Spring Boot
/// app shuts down cleanly, then SIGKILL for whatever is still there after
/// the grace time. `false` when the group did not exist.
pub fn stop_process_group(group: u32) -> bool {
    // Never 0 or 1: those would signal the proxy's own group or every process.
    let Some(group) = libc::pid_t::try_from(group).ok().filter(|group| *group > 1) else {
        return false;
    };
    let signal = |signal| unsafe { libc::killpg(group, signal) } == 0;
    if !signal(libc::SIGTERM) {
        return false;
    }
    lsp_info!("Stopping the processes of the server's group {group}");
    if wait_until(GROUP_TERM_GRACE, || !signal(0)) {
        return true;
    }
    lsp_warn!("Processes in the server's group {group} ignored SIGTERM; killing them");
    signal(libc::SIGKILL);
    true
}

/// Poll `done` until it holds or `timeout` passed; whether it held.
fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

/// The guard process of a running server.
pub struct Guard {
    child: Child,
    stdin: ChildStdin,
}

impl Guard {
    /// Start a guard for the server's process group. Its stdin is a pipe
    /// only the proxy writes to, so it reads the end of the pipe once the
    /// proxy is gone, however the proxy ended.
    pub fn start(group: u32) -> Option<Self> {
        let started = env::current_exe().and_then(|program| {
            Command::new(program)
                .env(GUARD_GROUP_ENV, group.to_string())
                .stdin(Stdio::piped())
                // Not the editor's pipes: Zed waits for the proxy's stdout to
                // close when it shuts the server down.
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        });
        match started {
            Ok(mut child) => {
                let stdin = child.stdin.take()?;
                Some(Self { child, stdin })
            }
            Err(error) => {
                lsp_warn!(
                    "Could not start the guard that stops the server with the proxy: {error}"
                );
                None
            }
        }
    }

    /// The proxy stopped the server itself: let the guard exit without
    /// signaling anything.
    pub fn release(mut self) {
        let _ = self.stdin.write_all(&[RELEASE]);
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

/// The process group a guard was started for, when this process is one.
pub fn guard_group_from_env() -> Option<u32> {
    env::var(GUARD_GROUP_ENV).ok()?.parse().ok()
}

/// Run as the guard: wait until the proxy releases the guard or is gone. In
/// the second case stop the server's process group.
pub fn watch(mut proxy: impl Read, group: u32) {
    let mut byte = [0u8; 1];
    loop {
        match proxy.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == RELEASE => return,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    stop_process_group(group);
}

/// The file naming the server a proxy started for a worktree.
pub struct ServerRecord(PathBuf);

/// A server as written to its [`ServerRecord`].
#[derive(Debug, PartialEq)]
struct RecordedServer {
    /// The server's pid, which is also the id of its process group.
    pid: u32,
    /// The proxy that started it.
    proxy: u32,
    /// When the server started, as `ps` shows it: tells the server apart
    /// from a later process that got the same pid.
    started: String,
}

impl RecordedServer {
    fn parse(content: &str) -> Option<Self> {
        let mut lines = content.lines();
        let pid = lines.next()?.trim().parse().ok()?;
        let proxy = lines.next()?.trim().parse().ok()?;
        let started = lines.next()?.trim().to_string();
        (!started.is_empty()).then_some(Self {
            pid,
            proxy,
            started,
        })
    }

    fn content(&self) -> String {
        format!("{}\n{}\n{}\n", self.pid, self.proxy, self.started)
    }
}

/// The parent and start time of a running process, as `ps` shows them.
#[derive(Debug, PartialEq)]
struct ProcessInfo {
    parent: u32,
    started: String,
}

/// `None` when the process does not exist.
fn process_info(pid: u32) -> Option<ProcessInfo> {
    let output = Command::new("ps")
        .args(["-o", "ppid=", "-o", "lstart=", "-p", &pid.to_string()])
        // The same start time format in every locale.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_process_info(&String::from_utf8_lossy(&output.stdout))
}

/// One line of `ps -o ppid= -o lstart=`: the parent pid, then the start time.
fn parse_process_info(line: &str) -> Option<ProcessInfo> {
    let mut words = line.split_whitespace();
    let parent = words.next()?.parse().ok()?;
    let started = words.collect::<Vec<_>>().join(" ");
    (!started.is_empty()).then_some(ProcessInfo { parent, started })
}

/// Whether a process with this pid exists: a cheap check (no `ps`) for
/// waits that poll.
fn process_exists(pid: u32) -> bool {
    libc::pid_t::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
}

impl ServerRecord {
    /// The record of the IntelliJ server for the worktree whose port file is
    /// named `port_file_name`, next to that port file.
    pub fn new(workdir: &str, port_file_name: &str) -> Self {
        Self(
            Path::new(workdir)
                .join("proxy")
                .join(format!("{port_file_name}.server")),
        )
    }

    /// Before a new server starts: stop the previous server of this
    /// worktree if it lost its proxy, or wait for it while its proxy shuts
    /// it down. A server whose proxy keeps running (the same folder open in
    /// a second window) is left alone after the wait.
    pub fn stop_previous_server(&self) {
        let Some(previous) = fs::read_to_string(&self.0)
            .ok()
            .as_deref()
            .and_then(RecordedServer::parse)
        else {
            return;
        };
        let current = |previous: &RecordedServer| {
            process_info(previous.pid).filter(|info| info.started == previous.started)
        };
        let Some(info) = current(&previous) else {
            return;
        };
        if info.parent != previous.proxy {
            lsp_info!(
                "The previous server of this project (pid {}) lost its proxy; stopping it",
                previous.pid
            );
            stop_process_group(previous.pid);
            return;
        }
        lsp_info!(
            "Waiting for the previous server of this project (pid {}) to stop",
            previous.pid
        );
        // Its proxy waits for it, so it does not stay behind as a zombie.
        let stopped = wait_until(PREVIOUS_SERVER_WAIT, || !process_exists(previous.pid));
        if !stopped {
            lsp_warn!(
                "The previous server of this project (pid {}) still runs, with its proxy",
                previous.pid
            );
        }
    }

    /// Name the server just started by this proxy.
    pub fn write(&self, server_pid: u32) {
        let Some(info) = process_info(server_pid) else {
            return;
        };
        let record = RecordedServer {
            pid: server_pid,
            proxy: std::process::id(),
            started: info.started,
        };
        let options = proxy_common::fs::WriteOptions {
            private: true,
            ..Default::default()
        };
        if let Err(error) =
            proxy_common::fs::write_atomically(&self.0, record.content().as_bytes(), options)
        {
            lsp_warn!("Could not record the server's pid: {error}");
        }
    }

    /// Remove the record once the server is gone, unless another proxy has
    /// recorded its own server there since.
    pub fn remove(&self, server_pid: u32) {
        let ours = fs::read_to_string(&self.0)
            .ok()
            .as_deref()
            .and_then(RecordedServer::parse)
            .is_some_and(|record| record.pid == server_pid && record.proxy == std::process::id());
        if ours {
            let _ = fs::remove_file(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// A shell in its own process group that started a helper, as the server
    /// starts a debuggee.
    fn group_with_helper() -> Child {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 60 & echo started; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = [0u8; 8];
        child.stdout.take().unwrap().read_exact(&mut line).unwrap();
        child
    }

    fn group_exists(group: u32) -> bool {
        let result = unsafe { libc::killpg(group as libc::pid_t, 0) };
        result == 0
    }

    #[test]
    fn processes_left_in_the_servers_group_are_stopped() {
        let mut server = group_with_helper();
        let group = server.id();
        // The server is killed, as the proxy kills it when the editor is gone.
        server.kill().unwrap();
        server.wait().unwrap();
        assert!(group_exists(group));
        assert!(stop_process_group(group));
        assert!(!group_exists(group));
        assert!(!stop_process_group(group));
    }

    #[test]
    fn the_guard_stops_the_group_when_the_proxy_is_gone() {
        let mut server = group_with_helper();
        let group = server.id();
        // The end of the pipe: the proxy was killed.
        watch(io::empty(), group);
        server.wait().unwrap();
        assert!(!group_exists(group));
    }

    #[test]
    fn a_released_guard_leaves_the_group_alone() {
        let mut server = group_with_helper();
        let group = server.id();
        watch(&[RELEASE][..], group);
        assert!(group_exists(group));
        stop_process_group(group);
        server.wait().unwrap();
    }

    #[test]
    fn records_and_ps_lines_are_read_back() {
        let record = RecordedServer {
            pid: 42,
            proxy: 7,
            started: "Wed Dec  9 10:00:00 2026".into(),
        };
        assert_eq!(RecordedServer::parse(&record.content()), Some(record));
        assert_eq!(RecordedServer::parse("42\n7\n"), None);
        assert_eq!(RecordedServer::parse("x\n7\nWed"), None);

        assert_eq!(
            parse_process_info("  123 Wed Dec  9 10:00:00 2026\n"),
            Some(ProcessInfo {
                parent: 123,
                started: "Wed Dec 9 10:00:00 2026".into()
            })
        );
        assert_eq!(parse_process_info(""), None);
    }

    fn temp_workdir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "intellij-proxy-guard-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proxy")).unwrap();
        dir
    }

    #[test]
    fn a_previous_server_without_its_proxy_is_stopped() {
        let dir = temp_workdir("orphan");
        let record = ServerRecord::new(dir.to_str().unwrap(), "worktree-intellij");
        let mut server = group_with_helper();
        let group = server.id();
        record.write(group);
        // Recorded with another proxy than its parent (this test): its proxy
        // is gone.
        let mut recorded = RecordedServer::parse(&fs::read_to_string(&record.0).unwrap()).unwrap();
        recorded.proxy = 1;
        fs::write(&record.0, recorded.content()).unwrap();

        record.stop_previous_server();
        server.wait().unwrap();
        assert!(!group_exists(group));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reused_pid_is_not_taken_for_the_previous_server() {
        let dir = temp_workdir("reused");
        let record = ServerRecord::new(dir.to_str().unwrap(), "worktree-intellij");
        let mut process = group_with_helper();
        let group = process.id();
        let recorded = RecordedServer {
            pid: group,
            proxy: 1,
            started: "Thu Jan  1 00:00:00 1970".into(),
        };
        fs::write(&record.0, recorded.content()).unwrap();

        record.stop_previous_server();
        assert!(group_exists(group));
        stop_process_group(group);
        process.wait().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_own_record_is_removed() {
        let dir = temp_workdir("remove");
        let record = ServerRecord::new(dir.to_str().unwrap(), "worktree-intellij");
        let mut process = group_with_helper();
        record.write(process.id());
        record.remove(process.id() + 1);
        assert!(record.0.exists());
        record.remove(process.id());
        assert!(!record.0.exists());
        stop_process_group(process.id());
        process.wait().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
