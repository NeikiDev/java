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
mod intellij_http;
mod intellij_proxy;
mod java_files;
mod java_source;
mod javadoc;
mod jdtls_proxy;
mod library_jobs;
mod library_sources;
mod maven_pom;
mod navigation_links;
mod query_methods;
mod related_tests;
mod spring_data;
mod spring_properties;
mod stack_trace_links;
mod test_runner;
mod todo_comments;

// The runtime shared with the other native binaries, under the paths the
// modules here have always used (`crate::output`, `crate::lsp_warn!`, ...).
use proxy_common::{json_walk, log, navigation_cache, output, pending, tcp, user_temp};
#[allow(unused_imports)]
use proxy_common::{lsp_debug, lsp_error, lsp_info, lsp_log, lsp_warn};

use output::Output;
use proxy_common::contract::{ServerMode, SERVER_MODE_ENV};
use proxy_common::server::Launch;

fn main() {
    let output = Output::start();
    log::init(output.clone());
    let launch = Launch::from_args("java-lsp-proxy");
    // The one place that looks at the server: everything after it belongs
    // to one of them.
    match ServerMode::from_env_value(std::env::var(SERVER_MODE_ENV).ok().as_deref()) {
        ServerMode::Jdtls => jdtls_proxy::run(launch, output),
        ServerMode::Intellij => intellij_proxy::run(launch, output),
    }
}
