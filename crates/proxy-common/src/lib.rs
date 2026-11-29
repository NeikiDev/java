//! Primitives shared by the Zed Java extension's native binaries
//! (`java-lsp-proxy` and `gradle-lsp-bridge`) and, except for [`platform`],
//! the WASM extension itself:
//!
//! - [`contract`]: names the extension and the proxy must agree on.
//! - [`fs`]: atomic file replacement.
//! - [`lsp`]: LSP message framing — a streaming reader, content parsing, and
//!   encoding helpers.
//! - [`platform`]: a parent-process monitor that terminates the spawned child
//!   when the editor that launched us goes away.
//! - [`uri`]: filesystem-path-to-`file://`-URI conversion.

pub mod contract;
pub mod fs;
pub mod lsp;
#[cfg(any(unix, windows))]
pub mod platform;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod uri;

#[cfg(feature = "tokio")]
pub use lsp::AsyncLspReader;
pub use lsp::{
    contains_subslice, encode_lsp, lsp_body, parse_content_length, parse_lsp_content, raw_has_id,
    send_cancel, send_lsp, LspReader, CONTENT_LENGTH, HEADER_SEP,
};
#[cfg(any(unix, windows))]
pub use platform::spawn_parent_monitor;
pub use uri::{file_uri_to_path, path_to_file_uri, zed_file_uri, ZED_PATH_ENCODE_SET};
