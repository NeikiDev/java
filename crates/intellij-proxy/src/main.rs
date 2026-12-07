mod argument_placeholders;
mod code_generation;
mod completion_triggers;
mod completions;
mod console_colors;
mod dap_relay;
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
mod library_jobs;
mod library_sources;
mod maven_pom;
mod navigation_links;
mod proxy;
mod query_methods;
mod related_tests;
mod spring_data;
mod spring_properties;
mod stack_trace_links;
mod todo_comments;

// The runtime shared with java-lsp-proxy, under the paths the modules here
// use (`crate::output`, `crate::lsp_warn!`, ...).
use proxy_common::{json_walk, log, navigation_cache, output, pending, tcp, user_temp};
#[allow(unused_imports)]
use proxy_common::{lsp_debug, lsp_error, lsp_info, lsp_log, lsp_warn};

use output::Output;
use proxy_common::server::Launch;

fn main() {
    let output = Output::start();
    log::init(output.clone());
    proxy::run(Launch::from_args("intellij-lsp-proxy"), output);
}
