//! The guard a proxy starts with its server stops the server's process
//! group once the proxy is gone, and leaves it alone once released.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

fn server() -> Child {
    Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap()
}

fn guard(server: &Child) -> Child {
    Command::new(env!("CARGO_BIN_EXE_intellij-lsp-proxy"))
        .env("INTELLIJ_LSP_PROXY_GUARD_GROUP", server.id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn the_guard_stops_the_server_when_the_proxy_is_gone() {
    let mut server = server();
    let mut guard = guard(&server);
    drop(guard.stdin.take());
    assert!(guard.wait().unwrap().success());
    let stopped = server.try_wait().unwrap().is_some();
    let _ = server.kill();
    let _ = server.wait();
    assert!(stopped, "the server still runs after its guard exited");
}

#[test]
fn a_released_guard_leaves_the_server_running() {
    let mut server = server();
    let mut guard = guard(&server);
    let mut pipe = guard.stdin.take().unwrap();
    pipe.write_all(b"r").unwrap();
    drop(pipe);
    assert!(guard.wait().unwrap().success());
    let running = server.try_wait().unwrap().is_none();
    let _ = server.kill();
    let _ = server.wait();
    assert!(running, "a released guard stopped the server");
}
