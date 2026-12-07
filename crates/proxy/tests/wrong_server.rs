//! java-lsp-proxy refuses to run a server it was not started for.

use std::process::{Command, Stdio};

#[test]
fn stops_when_started_for_the_intellij_server() {
    let output = Command::new(env!("CARGO_BIN_EXE_java-lsp-proxy"))
        .args(["workdir", "server-that-must-not-start"])
        .env("JAVA_LSP_PROXY_MODE", "intellij")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("java-lsp-proxy only runs JDTLS"),
        "{stderr}"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("window/logMessage"));
}
