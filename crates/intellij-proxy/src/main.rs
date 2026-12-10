mod agent_tools;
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
mod implement_methods;
mod import_progress;
mod incoming;
mod java_files;
mod java_source;
mod javadoc;
mod library_jobs;
mod library_sources;
mod maven_pom;
mod method_items;
mod navigation_links;
mod proxy;
mod query_methods;
mod related_tests;
#[cfg(unix)]
mod server_guard;
mod server_tools;
mod spring_data;
mod spring_properties;
mod stack_trace_links;
mod todo_comments;
mod void_semicolons;

// The runtime shared with java-lsp-proxy, under the paths the modules here
// use (`crate::output`, `crate::lsp_warn!`, ...).
use proxy_common::{json_walk, log, navigation_cache, output, pending, tcp, user_temp};
#[allow(unused_imports)]
use proxy_common::{lsp_debug, lsp_error, lsp_info, lsp_log, lsp_warn};

use output::Output;
use proxy_common::contract::{ServerMode, AGENT_TOOLS_ARG, SERVER_MODE_ENV};
use proxy_common::server::Launch;

fn main() {
    // Started by a proxy as the guard of its server (see `server_guard`):
    // only wait for that proxy to go away. No log: once the proxy is gone,
    // nothing reaches Zed's server log anymore.
    #[cfg(unix)]
    if let Some(group) = server_guard::guard_group_from_env() {
        server_guard::watch(std::io::stdin().lock(), group);
        return;
    }
    // Started by Zed as the context server for the AI agent (see
    // `agent_tools`): MCP on stdio instead of LSP.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(AGENT_TOOLS_ARG) {
        agent_tools::main(&args[1..]);
    }
    let output = Output::start();
    log::init(output.clone());
    // The extension sets the mode for the IntelliJ server only. Without it,
    // this program was named for JDTLS (`lsp_proxy_path` in
    // `lsp.jdtls.settings`): say so instead of running JDTLS without its
    // `jdt://` handling and with the IntelliJ port file.
    if ServerMode::from_env_value(std::env::var(SERVER_MODE_ENV).ok().as_deref())
        != ServerMode::Intellij
    {
        let message = "intellij-lsp-proxy only runs the IntelliJ server. JDTLS needs \
                       java-lsp-proxy: point lsp.jdtls.settings.lsp_proxy_path at it, \
                       or remove the setting to use the downloaded one.";
        eprintln!("{message}");
        lsp_error!("{message}");
        output.shutdown();
        std::process::exit(1);
    }
    proxy::run(Launch::from_args("intellij-lsp-proxy"), output);
}
