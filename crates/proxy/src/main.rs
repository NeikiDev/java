mod completions;
mod decompile;
mod http;
mod proxy;
mod test_runner;

// The runtime shared with intellij-lsp-proxy, under the paths the modules
// here use (`crate::output`, `crate::lsp_warn!`, ...).
use proxy_common::{json_walk, log, navigation_cache, output, pending, tcp, user_temp};
#[allow(unused_imports)]
use proxy_common::{lsp_debug, lsp_error, lsp_info, lsp_log, lsp_warn};

use output::Output;
use proxy_common::contract::{ServerMode, SERVER_MODE_ENV};
use proxy_common::server::Launch;

fn main() {
    let output = Output::start();
    log::init(output.clone());
    // A path set for the IntelliJ server (`lsp_proxy_path`) that still
    // names this program: say so instead of treating the server as JDTLS.
    if ServerMode::from_env_value(std::env::var(SERVER_MODE_ENV).ok().as_deref())
        == ServerMode::Intellij
    {
        let message = "java-lsp-proxy only runs JDTLS. The IntelliJ server needs \
                       intellij-lsp-proxy: point lsp.intellij.settings.lsp_proxy_path \
                       at it, or remove the setting to use the downloaded one.";
        eprintln!("{message}");
        lsp_error!("{message}");
        output.shutdown();
        std::process::exit(1);
    }
    proxy::run(Launch::from_args("java-lsp-proxy"), output);
}
