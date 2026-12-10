//! Primitives shared by the Zed Java extension's native binaries
//! (`java-lsp-proxy`, `intellij-lsp-proxy` and `gradle-lsp-bridge`) and,
//! except for [`platform`] and the `runtime` modules, the WASM extension
//! itself:
//!
//! - [`contract`]: names the extension and the proxy must agree on.
//! - [`fs`]: atomic file replacement.
//! - [`lsp`]: LSP message framing — a streaming reader, content parsing, and
//!   encoding helpers.
//! - [`platform`]: a parent-process monitor that terminates the spawned child
//!   when the editor that launched us goes away.
//! - [`uri`]: filesystem-path-to-`file://`-URI conversion.
//!
//! With the `runtime` feature, the parts the language server proxy runs on,
//! whichever server it fronts:
//!
//! - `output`: the single writer of the editor's stdout.
//! - `log`: `window/logMessage` notifications and the `lsp_*!` macros.
//! - `server`: starting the server, the stdio threads, stopping it.
//! - `side_channel`: the extension's requests over loopback HTTP.
//! - `side_channel_client`: the same requests from a native program.
//! - `pending`: responses to the proxy's own requests.
//! - `tcp`: loopback helpers.
//! - `case_renames`: file renames that only change case, in two steps on a
//!   disk that ignores case.
//! - `json_walk`: rewriting strings inside JSON values.
//! - `navigation_cache`: the files one server materializes for the editor,
//!   kept away from the other server.
//! - `user_temp`: per-user temp folders for those files.

pub mod contract;
pub mod fs;
pub mod lsp;
#[cfg(any(unix, windows))]
pub mod platform;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod uri;

#[cfg(feature = "runtime")]
pub mod case_renames;
#[cfg(feature = "runtime")]
pub mod json_walk;
#[cfg(feature = "runtime")]
pub mod log;
#[cfg(feature = "runtime")]
pub mod navigation_cache;
#[cfg(feature = "runtime")]
pub mod output;
#[cfg(feature = "runtime")]
pub mod pending;
#[cfg(feature = "runtime")]
pub mod server;
#[cfg(feature = "runtime")]
pub mod side_channel;
#[cfg(feature = "runtime")]
pub mod side_channel_client;
#[cfg(feature = "runtime")]
pub mod tcp;
#[cfg(feature = "runtime")]
pub mod user_temp;

#[cfg(feature = "tokio")]
pub use lsp::AsyncLspReader;
pub use lsp::{
    contains_subslice, encode_lsp, is_dap_frame, lsp_body, parse_content_length, parse_lsp_content,
    raw_has_id, send_cancel, send_lsp, LspReader, CONTENT_LENGTH, HEADER_SEP,
};
#[cfg(any(unix, windows))]
pub use platform::spawn_parent_monitor;
pub use uri::{file_uri_to_path, path_to_file_uri, zed_file_uri, ZED_PATH_ENCODE_SET};
