use std::path::{Path, PathBuf};

use proxy_common::{
    contract::{
        COMPLETION_OPTION, CURRENT_INITIALIZATION_OPTIONS_KEY, DECOMPILED_DIR,
        INTERACTIVE_REFACTORINGS_ENV, LAZY_INTENTIONS_OPTION, LIBRARY_SOURCES_DIR,
        METHOD_ARGUMENTS_ENV, MethodArguments, SERVER_MODE_ENV, ServerMode, TODO_TAGS_ENV,
        WORKSPACE_RELOAD_SETTING, WorkspaceReload, is_valid_todo_tag, todo_tags_env_value,
    },
    zed_file_uri,
};
use zed_extension_api::{
    self as zed, CodeLabel, CodeLabelSpan, LanguageServerId, Os, Worktree, current_platform,
    lsp::{Completion, CompletionKind},
    serde_json::{Map, Value, json},
    settings::LspSettings,
};

use crate::{
    config::{
        configured_path, get_intellij_server_path, get_intellij_system_directory, lsp_settings,
    },
    downloadable::Downloadable,
    intellij::{Intellij, eula_hash, launcher_path},
    intellij_config,
    jdtls::{default_cache_base_dir, per_worktree_dir},
    language_server::LanguageServer,
    native_binary::NativeBinary,
    util::{
        ArgsStringOrList, expand_home_path, get_curr_dir, path_to_string, refuse_cache_worktree,
        shell_env_var,
    },
};

/// Returned when the user listed `intellij` in `language_servers` (it is
/// opt-in via `opt_in_languages`) but has not accepted the agreement yet.
/// Returned before anything is downloaded. `"!intellij"` also stops the
/// server on Zed versions that ignore `opt_in_languages`.
const NOT_ACCEPTED: &str = "The IntelliJ language server is proprietary, requires an IntelliJ \
IDEA Ultimate or All Products Pack subscription, and is governed by the JetBrains User Agreement. \
To use it, set `lsp.intellij.settings.accept_eula` to `true`. To stop using it, add \
`\"!intellij\"` to `languages.Java.language_servers` (for example \
`[\"!intellij\", \"...\"]`).";

const DATA_SHARING_VALUES: &[&str] = &["none", "anonymous", "test", "full"];
const REGION_VALUES: &[&str] = &[
    "africa",
    "americas",
    "apac",
    "china",
    "europe",
    "middle_east",
    "oceania",
];

pub struct IntellijServer {
    intellij: Intellij,
    proxy: NativeBinary,
}

impl IntellijServer {
    pub fn new() -> Self {
        Self {
            intellij: Intellij,
            proxy: NativeBinary::INTELLIJ_PROXY,
        }
    }
}

impl LanguageServer for IntellijServer {
    const SERVER_ID: &'static str = "intellij";

    fn command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<zed::Command> {
        refuse_cache_worktree(
            worktree,
            &[LIBRARY_SOURCES_DIR, DECOMPILED_DIR],
            "the IntelliJ language server",
        )?;

        let configuration = lsp_settings(language_server_id, worktree);

        if !is_eula_accepted(&configuration) {
            return Err(NOT_ACCEPTED.to_string());
        }
        validate_workspace_reload(&configuration)?;

        let workdir = get_curr_dir()?;
        let custom_install = get_intellij_server_path(&configuration, worktree);
        let server_root = self
            .intellij
            .get_or_download(language_server_id, &configuration, worktree)
            .map_err(|err| format!("Failed to get the IntelliJ language server: {err}"))?;
        // Managed installs are relative to the extension work directory. A
        // user-configured path is used as written: WASI path rules do not
        // treat `C:\...` as absolute, so joining would corrupt it on Windows.
        let server_root = if custom_install.is_some() {
            server_root
        } else {
            workdir.join(server_root)
        };

        let launcher = launcher_path(&server_root, current_platform().0);
        // `accept_eula: true` accepts the agreement shipped with the server
        // build in use; the server verifies `--eula` against that agreement.
        let shipped = eula_hash(&server_root);
        let eula = if custom_install.is_some() {
            custom_install_eula_hash(shipped, configured_eula_hash(&configuration))?
        } else {
            shipped?
        };

        // The server locks its system directory, so every worktree needs its own.
        let system_parent = match get_intellij_system_directory(&configuration, worktree)? {
            Some(parent) => PathBuf::from(parent),
            None => default_cache_base_dir(worktree)
                .map_err(|err| format!("Failed to determine IntelliJ system path: {err}"))?,
        };
        let system_path = system_path_in(&system_parent, &worktree.root_path());

        // The proxy owns the server's stdio: it rewrites `jar:` library URIs
        // into openable files (`<workdir> <launcher> [launcher args...]`).
        let proxy_path = self
            .proxy
            .binary_path(&configuration, language_server_id, worktree)
            .map_err(|err| format!("Failed to get proxy binary path: {err}"))?;

        let mut args = vec![
            path_to_string(&workdir)?,
            path_to_string(&launcher)?,
            "--stdio".to_string(),
            "--eula".to_string(),
            eula,
            "--system-path".to_string(),
            path_to_string(&system_path)?,
        ];
        args.extend(privacy_args(&configuration)?);
        for certificate in ca_certificates(&configuration)? {
            let path = expand_home_path(worktree, certificate)?;
            args.extend(["--ca-certificate".to_string(), path]);
        }

        let inherited_java_options =
            shell_env_var(&worktree.shell_env(), "IJ_JAVA_OPTIONS").map(str::to_string);
        let license_file = configured_path(&configuration, worktree, "/license_file");

        let mut env = launch_env(&configuration, inherited_java_options, license_file)?;
        // Tells each proxy which server it was started for, so the wrong
        // one (`lsp_proxy_path` naming the other proxy) stops with a clear
        // message instead of running the server half-supported.
        env.push((
            SERVER_MODE_ENV.to_string(),
            ServerMode::Intellij.env_value().to_string(),
        ));
        if let Some(tags) = todo_tags(&configuration)? {
            env.push((TODO_TAGS_ENV.to_string(), todo_tags_env_value(&tags)));
        }
        if let Some(mode) = method_arguments(&configuration)? {
            env.push((
                METHOD_ARGUMENTS_ENV.to_string(),
                mode.setting_value().to_string(),
            ));
        }
        if let Some(enabled) = interactive_refactorings(&configuration)? {
            env.push((
                INTERACTIVE_REFACTORINGS_ENV.to_string(),
                enabled.to_string(),
            ));
        }

        Ok(zed::Command {
            command: proxy_path,
            args,
            env,
        })
    }

    fn initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        current_initialization_options(language_server_id, worktree).map(Some)
    }

    /// The server pulls VS Code-style dotted sections (`jetbrains.java`, …)
    /// with `workspace/configuration`; see [`intellij_config`] for how the
    /// user's settings are shaped so Zed's literal-key lookup resolves them.
    /// Zed also sends this value in `workspace/didChangeConfiguration` when
    /// settings change, without restarting the server. The initialization
    /// options it would start with now ride along, so the proxy can reload
    /// the workspace with them (`intellij.workspace.reloadOnBuildFileSave`).
    fn workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> zed::Result<Option<Value>> {
        let settings = lsp_settings(language_server_id, worktree);
        let configuration = intellij_config::workspace_configuration(settings);
        let options = current_initialization_options(language_server_id, worktree);
        Ok(Some(with_current_options(configuration, options)))
    }

    /// The server puts IntelliJ's lookup presentation into `labelDetails`:
    /// the tail text (` (java.util)`, `(String name)`) in `detail` and the
    /// type text (`List<Customer>`) in `description`. Zed's fallback label
    /// drops the tail, so imports of same-named classes look identical.
    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        let details = completion.label_details.as_ref();
        Some(completion_label(
            &completion.label,
            details.and_then(|details| details.detail.as_deref()),
            details.and_then(|details| details.description.as_deref()),
            completion.kind,
        ))
    }
}

/// `<label><tail> <type>`, filtered on the label alone.
fn completion_label(
    label: &str,
    tail: Option<&str>,
    type_text: Option<&str>,
    kind: Option<CompletionKind>,
) -> CodeLabel {
    let mut spans = vec![CodeLabelSpan::literal(label, highlight_for(kind))];
    if let Some(tail) = tail.filter(|tail| !tail.is_empty()) {
        spans.push(CodeLabelSpan::literal(tail, None));
    }
    if let Some(type_text) = type_text.filter(|text| !text.is_empty()) {
        spans.push(CodeLabelSpan::literal(" ", None));
        spans.push(CodeLabelSpan::literal(type_text, Some("type".into())));
    }
    CodeLabel {
        code: String::new(),
        spans,
        filter_range: (0..label.len()).into(),
    }
}

fn highlight_for(kind: Option<CompletionKind>) -> Option<String> {
    let name = match kind? {
        CompletionKind::Class
        | CompletionKind::Interface
        | CompletionKind::Enum
        | CompletionKind::Struct
        | CompletionKind::TypeParameter => "type",
        CompletionKind::Method | CompletionKind::Function | CompletionKind::Constructor => {
            "function"
        }
        CompletionKind::Field | CompletionKind::Property => "property",
        CompletionKind::Variable => "variable",
        CompletionKind::Constant | CompletionKind::EnumMember => "constant",
        CompletionKind::Keyword => "keyword",
        _ => return None,
    };
    Some(name.to_string())
}

/// `accept_eula` is a plain boolean: only `true` accepts.
fn is_eula_accepted(configuration: &Option<Value>) -> bool {
    configuration
        .as_ref()
        .and_then(|configuration| configuration.pointer("/accept_eula"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The agreement hash of a custom install. Extensions cannot read outside
/// their work directory, so unless the install's EULA.txt is readable the
/// user states its hash with `eula_hash`; the server verifies `--eula`
/// against the agreement it ships.
fn custom_install_eula_hash(
    shipped: zed::Result<String>,
    configured: Option<String>,
) -> zed::Result<String> {
    shipped.or_else(|err| {
        configured.ok_or_else(|| {
            format!(
                "{err}. Set `lsp.intellij.settings.eula_hash` to the first 16 hex digits of \
                     the SHA-256 of the server's EULA.txt when using `intellij_server_path`"
            )
        })
    })
}

/// Agreement hashes are hex; the server compares them case-insensitively.
fn configured_eula_hash(configuration: &Option<Value>) -> Option<String> {
    let hash = configuration
        .as_ref()?
        .pointer("/eula_hash")?
        .as_str()?
        .trim();
    (!hash.is_empty()).then(|| hash.to_ascii_lowercase())
}

/// The initialization options for `worktree` from the current settings.
fn current_initialization_options(
    language_server_id: &LanguageServerId,
    worktree: &Worktree,
) -> zed::Result<Value> {
    let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
    let settings = lsp_settings
        .as_ref()
        .and_then(|lsp_settings| lsp_settings.settings.clone());
    let user_options = lsp_settings.and_then(|lsp_settings| lsp_settings.initialization_options);
    initialization_options(
        settings,
        user_options,
        &worktree.root_path(),
        current_platform().0,
        &|path| expand_home_path(worktree, path),
    )
}

/// The workspace configuration with the current initialization options
/// under their key. The key holds nothing else: when the options cannot be
/// built from the settings, it is left out, also if the settings have a
/// key of that name.
fn with_current_options(mut configuration: Value, options: zed::Result<Value>) -> Value {
    let Some(entries) = configuration.as_object_mut() else {
        return configuration;
    };
    match options {
        Ok(options) => entries.insert(CURRENT_INITIALIZATION_OPTIONS_KEY.into(), options),
        Err(_) => entries.remove(CURRENT_INITIALIZATION_OPTIONS_KEY),
    };
    configuration
}

fn system_path_in(parent: &Path, worktree_root: &str) -> PathBuf {
    per_worktree_dir(parent, "intellij", worktree_root)
}

/// Build `initializationOptions` the way the official VS Code client does
/// (`sanitizedInitializationSettings`): the server reads build tool, JDK,
/// project, Bazel and completion settings here, not from
/// `workspace/configuration`. User-provided `initialization_options` win.
/// URIs are spelled like Zed's (`zed_file_uri`): the server matches
/// `buildTools` keys against the root URI it received verbatim.
/// `bazelSettings` uses the same key. `lazyIntentions` goes with
/// `interactive_refactorings`: the questions of refactorings need it.
fn initialization_options(
    settings: Option<Value>,
    user_options: Option<Value>,
    root: &str,
    os: Os,
    expand_home: &dyn Fn(String) -> zed::Result<String>,
) -> zed::Result<Value> {
    let asks_questions = interactive_refactorings(&settings)?.unwrap_or(true);
    let settings = settings
        .map(intellij_config::expand_dotted_keys)
        .unwrap_or(Value::Null);
    let intellij = settings.get("intellij").cloned().unwrap_or(Value::Null);
    let root_uri = zed_file_uri(root, os == Os::Windows);
    let mut options = Map::new();
    options.insert("importInspectionProfile".into(), json!(true));
    if asks_questions {
        options.insert(LAZY_INTENTIONS_OPTION.into(), json!(true));
    }
    options.insert(
        "bazelSettings".into(),
        json!({ root_uri.clone(): bazel_settings(&intellij, expand_home)? }),
    );

    if let Some(build_tool) = intellij.get("buildTool").and_then(Value::as_str) {
        options.insert("buildTools".into(), json!({ root_uri: build_tool }));
    }
    if let Some(sdk) = intellij
        .get("jdkForSymbolResolution")
        .and_then(Value::as_str)
    {
        options.insert("defaultSdk".into(), json!(sdk));
    }
    if let Some(projects) = intellij.get("projects").filter(|value| value.is_array()) {
        options.insert("projects".into(), projects.clone());
    }
    if let Some(completion) = intellij.get("completion").filter(|value| value.is_object()) {
        options.insert(COMPLETION_OPTION.into(), completion.clone());
    }
    if let Some(disable) = intellij
        .get("disableRocksDBWriteAheadLog")
        .and_then(Value::as_bool)
    {
        options.insert("disableRocksDBWriteAheadLog".into(), json!(disable));
    }
    if let Some(fork) = intellij.get("forkFromWorkspace").and_then(Value::as_str) {
        options.insert(
            "fromWorkspace".into(),
            json!(zed_file_uri(fork, os == Os::Windows)),
        );
    }

    if let Some(Value::Object(user)) = user_options {
        options.extend(user);
    }
    Ok(Value::Object(options))
}

/// `intellij.bazel.*` for one workspace folder, as the VS Code client sends
/// them in `bazelSettings`: `build` is `true` unless set, `projectview` is
/// left out unless set. The server resolves a relative `projectview`
/// against the project folder; a leading `~` is expanded here.
fn bazel_settings(
    intellij: &Value,
    expand_home: &dyn Fn(String) -> zed::Result<String>,
) -> zed::Result<Value> {
    let bazel = intellij.get("bazel").unwrap_or(&Value::Null);
    let mut settings = Map::new();
    settings.insert("build".into(), json!(bazel_build(bazel)?));
    if let Some(projectview) = bazel_projectview(bazel)? {
        settings.insert("projectview".into(), json!(expand_home(projectview)?));
    }
    Ok(Value::Object(settings))
}

fn bazel_build(bazel: &Value) -> zed::Result<bool> {
    match bazel.get("build") {
        None | Some(Value::Null) => Ok(true),
        Some(Value::Bool(build)) => Ok(*build),
        Some(other) => Err(format!(
            "`lsp.intellij.settings.intellij.bazel.build` must be true or false, not {other}"
        )),
    }
}

/// `None` when unset or empty.
fn bazel_projectview(bazel: &Value) -> zed::Result<Option<String>> {
    match bazel.get("projectview") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(path)) if path.trim().is_empty() => Ok(None),
        Some(Value::String(path)) => Ok(Some(path.clone())),
        Some(other) => Err(format!(
            "`lsp.intellij.settings.intellij.bazel.projectview` must be the path of a \
             `.bazelproject` file as a string, not {other}"
        )),
    }
}

/// `intellij.workspace.reloadOnBuildFileSave` is read live by the proxy,
/// which takes an unknown value for the default. Checked here so a wrong
/// value stops the start with a clear message.
fn validate_workspace_reload(configuration: &Option<Value>) -> zed::Result<()> {
    let Some(value) = configuration
        .clone()
        .map(intellij_config::expand_dotted_keys)
        .and_then(|settings| {
            settings
                .pointer(&settings_pointer(WORKSPACE_RELOAD_SETTING))
                .cloned()
        })
        .filter(|value| !value.is_null())
    else {
        return Ok(());
    };
    if value
        .as_str()
        .and_then(WorkspaceReload::from_setting_value)
        .is_some()
    {
        return Ok(());
    }
    let allowed: Vec<String> = WorkspaceReload::ALL
        .iter()
        .map(|mode| format!("\"{}\"", mode.setting_value()))
        .collect();
    Err(format!(
        "`lsp.intellij.settings.{WORKSPACE_RELOAD_SETTING}` must be one of {}, not {value}",
        allowed.join(", ")
    ))
}

/// The JSON pointer of a dotted setting name in the nested settings tree.
fn settings_pointer(setting: &str) -> String {
    format!("/{}", setting.replace('.', "/"))
}

fn setting_str<'a>(configuration: &'a Option<Value>, key: &str) -> Option<&'a str> {
    configuration.as_ref()?.get(key)?.as_str()
}

fn validated<'a>(
    configuration: &'a Option<Value>,
    key: &str,
    allowed: &[&str],
) -> zed::Result<Option<&'a str>> {
    match setting_str(configuration, key) {
        Some(value) if !allowed.contains(&value) => Err(format!(
            "Invalid `lsp.intellij.settings.{key}` value \"{value}\"; expected one of: {}",
            allowed.join(", ")
        )),
        value => Ok(value),
    }
}

/// Data-sharing and region are passed as flags so a stray
/// `INTELLIJ_DATA_SHARING`/`INTELLIJ_REGION` in the shell environment cannot
/// override the user's choice. Data sharing is always explicit (default
/// `none`).
fn privacy_args(configuration: &Option<Value>) -> zed::Result<Vec<String>> {
    let data_sharing =
        validated(configuration, "data_sharing", DATA_SHARING_VALUES)?.unwrap_or("none");
    let mut args = vec!["--data-sharing".to_string(), data_sharing.to_string()];
    if let Some(region) = validated(configuration, "region", REGION_VALUES)? {
        args.extend(["--region".to_string(), region.to_string()]);
    }
    Ok(args)
}

/// `ca_certificates`: CA files the server trusts in addition to the system's,
/// e.g. the private CA of a company license server.
fn ca_certificates(configuration: &Option<Value>) -> zed::Result<Vec<String>> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("ca_certificates"))
    else {
        return Ok(Vec::new());
    };
    serde_json::from_value(value.clone()).map_err(|err| {
        format!("`lsp.intellij.settings.ca_certificates` must be a list of file paths: {err}")
    })
}

/// `todo_tags`: the comment tags the proxy reports as diagnostics. `None`
/// when not set, so the proxy uses its defaults; `[]` turns them off.
fn todo_tags(configuration: &Option<Value>) -> zed::Result<Option<Vec<String>>> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("todo_tags"))
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let tags: Vec<String> = serde_json::from_value(value.clone()).map_err(|err| {
        format!("`lsp.intellij.settings.todo_tags` must be a list of strings: {err}")
    })?;
    if let Some(invalid) = tags.iter().find(|tag| !is_valid_todo_tag(tag)) {
        return Err(format!(
            "Invalid tag \"{invalid}\" in `lsp.intellij.settings.todo_tags`: a tag must not be \
             empty, longer than 32 characters, or contain spaces or commas"
        ));
    }
    Ok(Some(tags))
}

/// `guess_method_arguments`: what the proxy puts between the parentheses of a
/// completed method. `None` when not set, so the proxy uses its default.
fn method_arguments(configuration: &Option<Value>) -> zed::Result<Option<MethodArguments>> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("guess_method_arguments"))
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    value
        .as_str()
        .and_then(MethodArguments::from_setting_value)
        .map(Some)
        .ok_or_else(|| {
            let allowed: Vec<String> = MethodArguments::ALL
                .iter()
                .map(|mode| format!("\"{}\"", mode.setting_value()))
                .collect();
            format!(
                "`lsp.intellij.settings.guess_method_arguments` must be one of {}, not {value}",
                allowed.join(", ")
            )
        })
}

/// `interactive_refactorings`: whether the proxy lets the server ask for a
/// choice, options or a confirmation. `None` when not set, so the proxy uses
/// its default.
fn interactive_refactorings(configuration: &Option<Value>) -> zed::Result<Option<bool>> {
    let Some(value) = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("interactive_refactorings"))
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    value.as_bool().map(Some).ok_or_else(|| {
        format!(
            "`lsp.intellij.settings.interactive_refactorings` must be true or false, not {value}"
        )
    })
}

/// Environment the official VS Code extension sets for the server.
fn launch_env(
    configuration: &Option<Value>,
    inherited_java_options: Option<String>,
    license_file: Option<String>,
) -> zed::Result<Vec<(String, String)>> {
    let mut env = Vec::new();

    let jvm_args = configuration
        .as_ref()
        .and_then(|configuration| configuration.get("jvm_args"))
        .cloned()
        .map(serde_json::from_value::<ArgsStringOrList>)
        .transpose()
        .map_err(|err| format!("Invalid `lsp.intellij.settings.jvm_args`: {err}"))?
        .map(|args| match args {
            ArgsStringOrList::String(args) => args,
            ArgsStringOrList::List(args) => args
                .iter()
                .map(|arg| shell_quote(arg))
                .collect::<Vec<_>>()
                .join(" "),
        })
        .filter(|args| !args.trim().is_empty());
    let java_options = match (inherited_java_options.filter(|o| !o.is_empty()), jvm_args) {
        (Some(inherited), Some(args)) => Some(format!("{inherited} {args}")),
        (inherited, args) => args.or(inherited),
    };
    if let Some(java_options) = java_options {
        env.push(("IJ_JAVA_OPTIONS".to_string(), java_options));
    }
    if let Some(license_file) = license_file {
        env.push(("INTELLIJ_SERVER_LICENSE_FILE".to_string(), license_file));
    }
    if let Some(license_server) = setting_str(configuration, "license_server") {
        env.push((
            "JETBRAINS_LICENSE_SERVER".to_string(),
            license_server.to_string(),
        ));
    }

    Ok(env)
}

/// Quote one JVM argument for `IJ_JAVA_OPTIONS`, which the server's launcher
/// splits with POSIX shell rules (like the VS Code client's
/// `shellQuoteIfNeeded`). Unquoted, a backslash (Windows paths) would be
/// dropped and an apostrophe would stop the launcher.
fn shell_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._=:/@-".contains(&byte));
    if plain {
        return arg.to_string();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for character in arg.chars() {
        if matches!(character, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(configuration: Value) -> Vec<(String, String)> {
        launch_env(&Some(configuration), None, None).unwrap()
    }

    fn label_text(label: &CodeLabel) -> String {
        label
            .spans
            .iter()
            .map(|span| match span {
                CodeLabelSpan::Literal(literal) => literal.text.clone(),
                CodeLabelSpan::CodeRange(_) => String::new(),
            })
            .collect()
    }

    #[test]
    fn completion_labels_show_package_and_type() {
        let class = completion_label(
            "List",
            Some(" (java.util)"),
            None,
            Some(CompletionKind::Interface),
        );
        assert_eq!(label_text(&class), "List (java.util)");
        assert_eq!((class.filter_range.start, class.filter_range.end), (0, 4));

        let method = completion_label(
            "findByEmail",
            Some("(String email)"),
            Some("Optional<Customer>"),
            Some(CompletionKind::Method),
        );
        assert_eq!(
            label_text(&method),
            "findByEmail(String email) Optional<Customer>"
        );

        let plain = completion_label("var", Some(""), Some(""), None);
        assert_eq!(label_text(&plain), "var");
    }

    #[test]
    fn eula_must_be_explicitly_accepted() {
        assert!(!is_eula_accepted(&None));
        assert!(!is_eula_accepted(&Some(json!({}))));
        assert!(!is_eula_accepted(&Some(json!({ "accept_eula": false }))));
        assert!(!is_eula_accepted(&Some(json!({ "accept_eula": "true" }))));
        assert!(!is_eula_accepted(&Some(
            json!({ "accept_eula": "cd82e6cdaf2790f1" })
        )));
        assert!(is_eula_accepted(&Some(json!({ "accept_eula": true }))));
        assert_eq!(
            configured_eula_hash(&Some(json!({ "eula_hash": " AB12 " }))),
            Some("ab12".into())
        );
        assert_eq!(
            configured_eula_hash(&Some(json!({ "eula_hash": "" }))),
            None
        );
    }

    #[test]
    fn custom_installs_resolve_the_agreement_they_ship() {
        let unreadable = || Err::<String, String>("Failed to read /srv/EULA.txt".into());
        // A readable EULA.txt is authoritative.
        assert_eq!(
            custom_install_eula_hash(Ok("aaa".into()), Some("bbb".into())),
            Ok("aaa".into())
        );
        // Outside the work directory, the hash comes from `eula_hash`.
        assert_eq!(
            custom_install_eula_hash(unreadable(), Some("bbb".into())),
            Ok("bbb".into())
        );
        let err = custom_install_eula_hash(unreadable(), None).unwrap_err();
        assert!(err.contains("eula_hash"), "{err}");
    }

    #[test]
    fn jvm_args_lists_are_shell_quoted() {
        let env = launch_env(
            &Some(json!({
                "jvm_args": [r"-javaagent:C:\tools\agent.jar", "-Duser.name=O'Brien", "-Dx=\"$HOME\""]
            })),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            env,
            vec![(
                "IJ_JAVA_OPTIONS".into(),
                r#""-javaagent:C:\\tools\\agent.jar" "-Duser.name=O'Brien" "-Dx=\"\$HOME\"""#
                    .into()
            )]
        );
        assert_eq!(shell_quote("-Xmx4g"), "-Xmx4g");
        assert_eq!(shell_quote(""), "\"\"");
    }

    #[test]
    fn system_paths_are_per_worktree() {
        let parent = Path::new("/cache");
        assert_ne!(
            system_path_in(parent, "/p/one"),
            system_path_in(parent, "/p/two")
        );
        assert!(system_path_in(parent, "/p/one").starts_with(parent));
    }

    #[test]
    fn default_environment_is_empty() {
        assert!(env_of(json!({ "accept_eula": true })).is_empty());
    }

    #[test]
    fn settings_map_to_server_environment() {
        let env = launch_env(
            &Some(json!({
                "jvm_args": ["-Xmx4g", "-Dfoo=a b"],
                "license_server": "https://licenses.example",
            })),
            None,
            Some("/keys/idea.key".into()),
        )
        .unwrap();
        assert_eq!(
            env,
            vec![
                ("IJ_JAVA_OPTIONS".into(), "-Xmx4g \"-Dfoo=a b\"".into()),
                (
                    "INTELLIJ_SERVER_LICENSE_FILE".into(),
                    "/keys/idea.key".into()
                ),
                (
                    "JETBRAINS_LICENSE_SERVER".into(),
                    "https://licenses.example".into()
                ),
            ]
        );
    }

    #[test]
    fn jvm_args_extend_inherited_options() {
        let env = launch_env(
            &Some(json!({ "jvm_args": "-Xmx4g" })),
            Some("-Dproxy=1".to_string()),
            None,
        )
        .unwrap();
        assert_eq!(
            env,
            vec![("IJ_JAVA_OPTIONS".into(), "-Dproxy=1 -Xmx4g".into())]
        );

        let env = launch_env(&None, Some("-Dproxy=1".to_string()), None).unwrap();
        assert_eq!(env, vec![("IJ_JAVA_OPTIONS".into(), "-Dproxy=1".into())]);
    }

    #[test]
    fn method_arguments_are_off_or_parameter_names() {
        let setting = |value: Value| Some(json!({ "guess_method_arguments": value }));
        assert_eq!(method_arguments(&None), Ok(None));
        assert_eq!(method_arguments(&setting(Value::Null)), Ok(None));
        assert_eq!(
            method_arguments(&setting(json!("off"))),
            Ok(Some(MethodArguments::Off))
        );
        assert_eq!(
            method_arguments(&setting(json!("insertParameterNames"))),
            Ok(Some(MethodArguments::ParameterNames))
        );
        let error = method_arguments(&setting(json!("insertBestGuessedArguments"))).unwrap_err();
        assert!(
            error.contains("\"off\", \"insertParameterNames\""),
            "{error}"
        );
        assert!(method_arguments(&setting(json!(false))).is_err());
    }

    #[test]
    fn interactive_refactorings_are_true_or_false() {
        let setting = |value: Value| Some(json!({ "interactive_refactorings": value }));
        assert_eq!(interactive_refactorings(&None), Ok(None));
        assert_eq!(interactive_refactorings(&setting(Value::Null)), Ok(None));
        assert_eq!(
            interactive_refactorings(&setting(json!(false))),
            Ok(Some(false))
        );
        assert_eq!(
            interactive_refactorings(&setting(json!(true))),
            Ok(Some(true))
        );
        assert!(interactive_refactorings(&setting(json!("false"))).is_err());
    }

    #[test]
    fn todo_tags_are_a_list_of_valid_tags() {
        assert_eq!(todo_tags(&None).unwrap(), None);
        assert_eq!(
            todo_tags(&Some(json!({ "todo_tags": null }))).unwrap(),
            None
        );
        assert_eq!(
            todo_tags(&Some(json!({ "todo_tags": ["TODO", "HACK"] }))).unwrap(),
            Some(vec!["TODO".to_string(), "HACK".to_string()])
        );
        assert_eq!(
            todo_tags(&Some(json!({ "todo_tags": [] }))).unwrap(),
            Some(Vec::new())
        );
        assert!(todo_tags(&Some(json!({ "todo_tags": "TODO" }))).is_err());
        assert!(todo_tags(&Some(json!({ "todo_tags": ["TO DO"] }))).is_err());
        assert!(todo_tags(&Some(json!({ "todo_tags": ["A,B"] }))).is_err());
        assert!(todo_tags(&Some(json!({ "todo_tags": [""] }))).is_err());
    }

    #[test]
    fn privacy_choices_are_explicit_flags() {
        assert_eq!(privacy_args(&None).unwrap(), ["--data-sharing", "none"]);
        assert_eq!(
            privacy_args(&Some(
                json!({ "data_sharing": "anonymous", "region": "europe" })
            ))
            .unwrap(),
            ["--data-sharing", "anonymous", "--region", "europe"]
        );
        assert!(privacy_args(&Some(json!({ "region": "mars" }))).is_err());
        assert!(privacy_args(&Some(json!({ "data_sharing": "some" }))).is_err());
        assert!(privacy_args(&Some(json!({ "data_sharing": "test" }))).is_ok());
    }

    #[test]
    fn ca_certificates_are_a_list_of_paths() {
        assert!(ca_certificates(&None).unwrap().is_empty());
        assert_eq!(
            ca_certificates(&Some(
                json!({ "ca_certificates": ["/ca/a.pem", "~/b.pem"] })
            ))
            .unwrap(),
            ["/ca/a.pem", "~/b.pem"]
        );
        assert!(ca_certificates(&Some(json!({ "ca_certificates": "/ca/a.pem" }))).is_err());
    }

    #[test]
    fn the_current_options_key_holds_only_what_the_extension_built() {
        let settings = json!({ CURRENT_INITIALIZATION_OPTIONS_KEY: { "buildTools": {} }, "a": 1 });
        assert_eq!(
            with_current_options(settings.clone(), Ok(json!({ "defaultSdk": "/jdk" }))),
            json!({ CURRENT_INITIALIZATION_OPTIONS_KEY: { "defaultSdk": "/jdk" }, "a": 1 })
        );
        assert_eq!(
            with_current_options(settings, Err("bad setting".into())),
            json!({ "a": 1 })
        );
        assert_eq!(
            with_current_options(Value::Null, Ok(json!({}))),
            Value::Null
        );
    }

    fn options_of(settings: Option<Value>, user_options: Option<Value>) -> zed::Result<Value> {
        let expand_home =
            |path: String| -> zed::Result<String> { Ok(path.replacen('~', "/home/me", 1)) };
        initialization_options(settings, user_options, "/p", Os::Linux, &expand_home)
    }

    #[test]
    fn server_settings_become_initialization_options() {
        let options = options_of(
            Some(json!({
                "intellij.buildTool": "gradle",
                "intellij": {
                    "jdkForSymbolResolution": "/jdk",
                    "projects": [{ "root": "/p" }],
                    "completion": { "caseSensitivity": "all" },
                    "forkFromWorkspace": "/main"
                }
            })),
            None,
        )
        .unwrap();
        assert_eq!(
            options,
            json!({
                "importInspectionProfile": true,
                "lazyIntentions": true,
                "bazelSettings": { "file:///p": { "build": true } },
                "buildTools": { "file:///p": "gradle" },
                "defaultSdk": "/jdk",
                "projects": [{ "root": "/p" }],
                "completion": { "caseSensitivity": "all" },
                "fromWorkspace": "file:///main"
            })
        );
    }

    #[test]
    fn user_initialization_options_override_defaults() {
        assert_eq!(
            options_of(None, None).unwrap(),
            json!({
                "importInspectionProfile": true,
                "lazyIntentions": true,
                "bazelSettings": { "file:///p": { "build": true } }
            })
        );
        assert_eq!(
            options_of(
                Some(json!({ "intellij.buildTool": "maven" })),
                Some(json!({
                    "importInspectionProfile": false,
                    "lazyIntentions": false,
                    "buildTools": {},
                    "bazelSettings": {}
                })),
            )
            .unwrap(),
            json!({
                "importInspectionProfile": false,
                "lazyIntentions": false,
                "buildTools": {},
                "bazelSettings": {}
            })
        );
    }

    #[test]
    fn lazy_code_actions_go_with_the_questions_of_refactorings() {
        let lazy = |settings: Value| {
            options_of(Some(settings), None).map(|options| options["lazyIntentions"].clone())
        };
        assert_eq!(lazy(json!({})), Ok(json!(true)));
        assert_eq!(
            lazy(json!({ "interactive_refactorings": true })),
            Ok(json!(true))
        );
        assert_eq!(
            lazy(json!({ "interactive_refactorings": false })),
            Ok(Value::Null)
        );
        assert!(lazy(json!({ "interactive_refactorings": "no" })).is_err());
    }

    #[test]
    fn bazel_settings_are_sent_per_workspace_folder() {
        let dotted = options_of(
            Some(json!({
                "intellij.bazel.projectview": "~/views/app.bazelproject",
                "intellij.bazel.build": false
            })),
            None,
        )
        .unwrap();
        let nested = options_of(
            Some(json!({ "intellij": { "bazel": {
                "projectview": "~/views/app.bazelproject",
                "build": false
            } } })),
            None,
        )
        .unwrap();
        assert_eq!(dotted, nested);
        assert_eq!(
            dotted["bazelSettings"],
            json!({ "file:///p": {
                "build": false,
                "projectview": "/home/me/views/app.bazelproject"
            } })
        );
    }

    #[test]
    fn relative_and_empty_projectviews_are_kept_for_the_server() {
        let projectview = |value: Value| {
            options_of(Some(json!({ "intellij.bazel.projectview": value })), None)
                .map(|options| options["bazelSettings"]["file:///p"]["projectview"].clone())
        };
        assert_eq!(
            projectview(json!("tools/ide.bazelproject")),
            Ok(json!("tools/ide.bazelproject"))
        );
        assert_eq!(projectview(json!("")), Ok(Value::Null));
        assert_eq!(projectview(Value::Null), Ok(Value::Null));
    }

    #[test]
    fn bazel_settings_of_the_wrong_type_are_errors() {
        let error = options_of(Some(json!({ "intellij.bazel.build": "no" })), None).unwrap_err();
        assert!(
            error.contains("intellij.bazel.build` must be true or false"),
            "{error}"
        );
        let error =
            options_of(Some(json!({ "intellij.bazel.projectview": ["a"] })), None).unwrap_err();
        assert!(
            error.contains("intellij.bazel.projectview` must be"),
            "{error}"
        );
    }

    #[test]
    fn workspace_reload_mode_is_one_of_the_official_values() {
        assert_eq!(validate_workspace_reload(&None), Ok(()));
        for mode in ["always", "prompt", "never"] {
            let dotted = json!({ "intellij.workspace.reloadOnBuildFileSave": mode });
            assert_eq!(validate_workspace_reload(&Some(dotted)), Ok(()));
        }
        let nested = json!({ "intellij": { "workspace": { "reloadOnBuildFileSave": null } } });
        assert_eq!(validate_workspace_reload(&Some(nested)), Ok(()));
        let error = validate_workspace_reload(&Some(json!({
            "intellij": { "workspace": { "reloadOnBuildFileSave": "sometimes" } }
        })))
        .unwrap_err();
        assert!(
            error.contains("\"always\", \"prompt\", \"never\", not \"sometimes\""),
            "{error}"
        );
        assert!(
            validate_workspace_reload(&Some(json!({
                "intellij.workspace.reloadOnBuildFileSave": true
            })))
            .is_err()
        );
    }
}
