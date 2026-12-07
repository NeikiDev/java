//! intellij-lsp-proxy refuses to run a server it was not started for.

use std::process::{Command, Stdio};

#[test]
fn stops_when_started_for_jdtls() {
    let output = Command::new(env!("CARGO_BIN_EXE_intellij-lsp-proxy"))
        .args(["workdir", "server-that-must-not-start"])
        .env_remove("JAVA_LSP_PROXY_MODE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("intellij-lsp-proxy only runs the IntelliJ server"),
        "{stderr}"
    );
    // The editor gets the same message in the server log.
    assert!(String::from_utf8_lossy(&output.stdout).contains("window/logMessage"));
}
