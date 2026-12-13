//! What the proxy adds in Java files: completion items
//! ([`crate::spring_data`], [`crate::file_templates`], [`crate::javadoc`])
//! and code actions ([`crate::code_generation`], [`crate::related_tests`],
//! [`crate::implement_methods`], [`crate::project_reload`]).
//!
//! Where one of them applies, the editor's request is not forwarded. The
//! proxy sends the same request to the server itself, builds its own part
//! at the same time and answers with both: its completion items before the
//! server's, its code actions after them. A Javadoc comment is the
//! exception: the server has nothing to add after `/**`, so the proxy
//! answers alone, without waiting for it.
//!
//! These requests carry a position but not the text around it, so the text
//! of open Java files is mirrored here. The same mirror gives the `TODO`
//! comments that are added to the server's diagnostics
//! ([`crate::todo_comments`]).
//!
//! Zed asks for code actions whenever the cursor rests, to decide whether to
//! show the light bulb. The generated actions need the file's symbols from
//! the server, so those are cached per file revision: moving the cursor
//! through an unchanged file costs the server one `documentSymbol` request,
//! not one per cursor move.

use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use proxy_common::contract::{DECOMPILED_DIR, LIBRARY_SOURCES_DIR};
use serde_json::{json, Map, Value};

use crate::{
    code_generation,
    completions::demote_unlikely_types,
    documents::{document_uri, is_lifecycle_notification, track, Documents},
    existing_parentheses::ExistingParentheses,
    file_templates::{new_file_at, NewFile},
    implement_methods::{self, ImplementMethods},
    incoming::Incoming,
    javadoc::{javadoc_at, Javadoc},
    output::Output,
    project_reload::ProjectReload,
    related_tests::{self, RelatedTests},
    spring_data::{method_name_at, MethodName},
    todo_comments::{Tags, TodoDiagnostics},
    void_semicolons::VoidSemicolons,
};
use proxy_common::side_channel::LspChannel;

/// Marks the proxy's items in `data`, so their `completionItem/resolve` is
/// answered here: the server does not know them.
const ITEM_MARKER: &str = "javaLspProxyItem";
/// How long the server may take for a request the proxy forwards itself,
/// and for one it only needs to build its own part.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// LSP `InsertTextFormat`s.
pub const PLAIN_TEXT: u8 = 1;
pub const SNIPPET: u8 = 2;

pub struct JavaFiles<W> {
    channel: LspChannel<W>,
    output: Output,
    documents: Documents,
    symbols: SymbolCache,
    related_tests: RelatedTests,
    implement_methods: ImplementMethods,
    todo: Option<TodoDiagnostics>,
    reload: Option<ProjectReload>,
}

/// The server's `documentSymbol` result of each open Java file, kept until
/// the file changes.
#[derive(Clone, Default)]
struct SymbolCache {
    state: Arc<Mutex<SymbolState>>,
}

#[derive(Default)]
struct SymbolState {
    /// Bumped by every lifecycle notification of a file.
    revisions: HashMap<String, u64>,
    next_revision: u64,
    /// Symbols and the revision they were fetched at.
    cached: HashMap<String, (u64, Arc<Value>)>,
}

impl SymbolCache {
    /// The file changed (or was opened or closed): its symbols are stale.
    fn changed(&self, uri: &str, closed: bool) {
        let mut state = self.state.lock().unwrap();
        state.cached.remove(uri);
        if closed {
            state.revisions.remove(uri);
        } else {
            state.next_revision += 1;
            let revision = state.next_revision;
            state.revisions.insert(uri.to_string(), revision);
        }
    }

    fn revision(&self, uri: &str) -> u64 {
        let state = self.state.lock().unwrap();
        state.revisions.get(uri).copied().unwrap_or_default()
    }

    fn get(&self, uri: &str, revision: u64) -> Option<Arc<Value>> {
        let state = self.state.lock().unwrap();
        let (cached_at, symbols) = state.cached.get(uri)?;
        (*cached_at == revision).then(|| Arc::clone(symbols))
    }

    /// Keep `symbols`, fetched at `revision`, unless the file changed (or
    /// closed) while they were on their way.
    fn store(&self, uri: &str, revision: u64, symbols: Arc<Value>) {
        let mut state = self.state.lock().unwrap();
        if state.revisions.get(uri) == Some(&revision) {
            state.cached.insert(uri.to_string(), (revision, symbols));
        }
    }

    /// The symbols of `uri` at `revision`, from the cache or the server.
    fn fetch<W: Write>(&self, channel: &LspChannel<W>, uri: &str, revision: u64) -> Arc<Value> {
        if let Some(symbols) = self.get(uri, revision) {
            return symbols;
        }
        let mut response = channel.send_request(
            "textDocument/documentSymbol".into(),
            json!({ "textDocument": { "uri": uri } }),
            LOOKUP_TIMEOUT,
        );
        let symbols = Arc::new(response["result"].take());
        // Errors, timeouts and empty answers (a server still importing the
        // project may have none yet) are not remembered: the next request
        // asks again.
        if symbols
            .as_array()
            .is_some_and(|symbols| !symbols.is_empty())
        {
            self.store(uri, revision, Arc::clone(&symbols));
        }
        symbols
    }
}

/// The proxy's completion at a position.
enum Own {
    QueryMethod(MethodName),
    NewFile(NewFile),
    Javadoc(Javadoc),
}

impl Own {
    fn at(text: &str, position: &Value) -> Option<Self> {
        let javadoc = || javadoc_at(text, position).map(Self::Javadoc);
        let query_method = || method_name_at(text, position).map(Self::QueryMethod);
        let new_file = || new_file_at(text, position).map(Self::NewFile);
        javadoc().or_else(query_method).or_else(new_file)
    }

    fn items<W: Write>(&self, channel: &LspChannel<W>, uri: &str) -> Vec<Value> {
        match self {
            Self::QueryMethod(method_name) => method_name.items(channel, uri),
            Self::NewFile(new_file) => new_file.items(channel, uri),
            Self::Javadoc(javadoc) => vec![javadoc.item()],
        }
    }
}

impl<W: Write + Send + 'static> JavaFiles<W> {
    pub fn new(channel: LspChannel<W>, output: Output) -> Self {
        Self {
            channel,
            output,
            documents: Documents::default(),
            symbols: SymbolCache::default(),
            related_tests: RelatedTests::default(),
            implement_methods: ImplementMethods::default(),
            todo: None,
            reload: None,
        }
    }

    /// Offer to reload the project in the code actions while it helps.
    pub fn offer_reload(&mut self, reload: ProjectReload) {
        self.reload = Some(reload);
    }

    /// Takes the second pair of parentheses off the server's completions in
    /// front of a `(`, which it finds in the text of the open Java files.
    pub fn existing_parentheses(&self) -> ExistingParentheses {
        ExistingParentheses::new(self.documents.clone())
    }

    /// Ends the server's `void` methods with a `;` where they end a
    /// statement, which it finds in the text of the open Java files.
    pub fn void_semicolons(&self) -> VoidSemicolons {
        VoidSemicolons::new(self.documents.clone())
    }

    /// Report the comment `tags` of open Java files as diagnostics. The
    /// returned handle completes the server's answers; `None` without tags.
    pub fn report_todo_comments(&mut self, tags: &[String]) -> Option<TodoDiagnostics> {
        let tags = Tags::new(tags);
        if tags.is_empty() {
            return None;
        }
        let todo = TodoDiagnostics::new(tags, self.documents.clone());
        self.todo = Some(todo.clone());
        Some(todo)
    }

    /// Look at an editor message; returns whether the proxy answers it
    /// itself, so the server must not see it.
    pub fn handle(&self, incoming: &Incoming) -> bool {
        if incoming.mentions(ITEM_MARKER.as_bytes()) && self.resolve_own_item(incoming) {
            return true;
        }
        if related_tests::open(&self.channel, &self.output, incoming) {
            return true;
        }
        if !may_concern_java_text(incoming) {
            return false;
        }
        let Some(message) = incoming.message() else {
            return false;
        };
        let Some(uri) = document_uri(message).filter(|uri| uri.ends_with(".java")) else {
            return false;
        };
        let method = message.get("method").and_then(Value::as_str);
        if is_lifecycle_notification(method) {
            track(&mut self.documents.lock().unwrap(), uri, message);
            let closed = method == Some("textDocument/didClose");
            self.symbols.changed(uri, closed);
            self.implement_methods.files_changed();
            if let Some(todo) = &self.todo {
                todo.track(uri, message);
            }
            return false;
        }
        match method {
            Some("textDocument/completion") => self.complete(uri, message),
            Some("textDocument/codeAction") => self.code_actions(uri, message),
            Some("textDocument/diagnostic") => {
                // The server answers; the tags are added to its answer.
                if let Some(todo) = &self.todo {
                    todo.request(uri, message);
                }
                false
            }
            _ => false,
        }
    }

    /// Resolving one of the proxy's items adds nothing: answer with the item.
    fn resolve_own_item(&self, incoming: &Incoming) -> bool {
        let Some(message) = incoming.message() else {
            return false;
        };
        let is_own = message["method"] == "completionItem/resolve"
            && message
                .pointer(&format!("/params/data/{ITEM_MARKER}"))
                .is_some();
        let Some(id) = message.get("id").filter(|_| is_own) else {
            return false;
        };
        self.output
            .send_value(&json!({ "jsonrpc": "2.0", "id": id, "result": message["params"] }))
    }

    fn complete(&self, uri: &str, message: &Value) -> bool {
        let (Some(id), Some(params)) = (message.get("id"), message.get("params")) else {
            return false;
        };
        let own = {
            let documents = self.documents.lock().unwrap();
            documents
                .get(uri)
                .and_then(|text| Own::at(text, params.get("position")?))
        };
        let Some(own) = own else {
            return false;
        };
        if let Own::Javadoc(javadoc) = &own {
            return self.output.send_value(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "isIncomplete": false, "items": [javadoc.item()] }
            }));
        }
        let (channel, uri, params) = (self.channel.clone(), uri.to_string(), params.clone());
        self.output
            .respond_from_worker("java-completions", id.clone(), move || {
                // The proxy's items and the server's do not depend on each
                // other, so they are fetched at the same time.
                let (items, mut response) = thread::scope(|scope| {
                    let items = scope.spawn(|| own.items(&channel, &uri));
                    let response = channel.send_request(
                        "textDocument/completion".into(),
                        params,
                        FORWARD_TIMEOUT,
                    );
                    (items.join().unwrap_or_default(), response)
                });
                demote_unlikely_types(&mut response);
                merged(response["result"].take(), items)
            })
    }
}

impl<W: Write + Send + 'static> JavaFiles<W> {
    fn code_actions(&self, uri: &str, message: &Value) -> bool {
        let (Some(id), Some(params)) = (message.get("id"), message.get("params")) else {
            return false;
        };
        if !code_generation::may_offer(params)
            && !related_tests::may_offer(params)
            && !implement_methods::may_offer(params)
        {
            return false;
        }
        let Some(text) = self.documents.lock().unwrap().get(uri).cloned() else {
            return false;
        };
        // Changes are applied on this (the editor's) thread too, so the
        // revision belongs to exactly this text.
        let revision = self.symbols.revision(uri);
        let (channel, uri, params) = (self.channel.clone(), uri.to_string(), params.clone());
        let symbols = self.symbols.clone();
        let related_tests = self.related_tests.clone();
        let implement_methods = self.implement_methods.clone();
        let on_package_line = is_package_line(&text, &params);
        let reload = self
            .reload
            .as_ref()
            .and_then(|reload| reload.code_action(&params, on_package_line));
        self.output
            .respond_from_worker("java-code-actions", id.clone(), move || {
                let (implemented, generated, mut response) = thread::scope(|scope| {
                    let implemented = scope.spawn(|| {
                        implement_methods.action(&channel, &text, &uri, revision, &params)
                    });
                    let generated = scope.spawn(|| {
                        if !code_generation::may_offer(&params)
                            && !related_tests::may_offer(&params)
                        {
                            return Vec::new();
                        }
                        let symbols = symbols.fetch(&channel, &uri, revision);
                        let mut actions = code_generation::actions(&text, &uri, &symbols, &params);
                        actions.extend(related_tests.actions(&channel, &uri, &symbols, &params));
                        actions
                    });
                    let response = channel.send_request(
                        "textDocument/codeAction".into(),
                        params.clone(),
                        FORWARD_TIMEOUT,
                    );
                    (
                        implemented.join().ok().flatten(),
                        generated.join().unwrap_or_default(),
                        response,
                    )
                });
                // The quick fix comes right after the server's, before the
                // generated members. The reload comes last.
                let actions = implemented
                    .into_iter()
                    .chain(generated)
                    .chain(reload)
                    .collect();
                with_actions(response["result"].take(), actions)
            })
    }
}

/// Whether the code actions of `params` are asked for on the `package` line
/// of `text`.
fn is_package_line(text: &str, params: &Value) -> bool {
    let Some(line) = params
        .pointer("/range/start/line")
        .and_then(Value::as_u64)
        .and_then(|line| usize::try_from(line).ok())
    else {
        return false;
    };
    text.lines()
        .nth(line)
        .is_some_and(|line| line.trim_start().starts_with("package "))
}

/// The server's code actions (a list, or nothing) followed by `actions`.
fn with_actions(server_result: Value, actions: Vec<Value>) -> Value {
    let mut all = match server_result {
        Value::Array(server_actions) => server_actions,
        _ => Vec::new(),
    };
    all.extend(actions);
    Value::Array(all)
}

/// Whether a raw editor message may open, change or close a Java file, or
/// ask for completion or code actions in one. Checked before parsing,
/// since most messages do neither. Library sources and decompiled classes
/// are not the project's files: the server knows them under other names.
fn may_concern_java_text(incoming: &Incoming) -> bool {
    let mentions = |text: &str| incoming.mentions(text.as_bytes());
    let is_handled = mentions("\"textDocument/did")
        || mentions("\"textDocument/completion\"")
        || mentions("\"textDocument/codeAction\"")
        || mentions("\"textDocument/diagnostic\"");
    let is_foreign = mentions(LIBRARY_SOURCES_DIR) || mentions(DECOMPILED_DIR);
    mentions(".java\"") && is_handled && !is_foreign
}

/// A completion item of the proxy, without its edit. `index` is its place
/// among the proxy's items, which all come before the server's.
pub fn own_item(index: usize, label: &str, kind: u8, insert_text_format: u8) -> Value {
    json!({
        "label": label,
        "kind": kind,
        "filterText": label,
        // A space sorts before the server's items.
        "sortText": format!(" {index:04}"),
        "insertTextFormat": insert_text_format,
        "data": { ITEM_MARKER: true },
    })
}

/// The server's completion result (a list, an array of items or nothing)
/// with `items` in front. Always incomplete: the items depend on the typed
/// text, so the editor must ask again as the user types.
fn merged(server_result: Value, mut items: Vec<Value>) -> Value {
    let mut list = match server_result {
        Value::Object(list) => list,
        Value::Array(server_items) => Map::from_iter([("items".to_string(), json!(server_items))]),
        _ => Map::new(),
    };
    if let Some(Value::Array(server_items)) = list.remove("items") {
        items.extend(server_items);
    }
    list.insert("isIncomplete".into(), json!(true));
    list.insert("items".into(), json!(items));
    Value::Object(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        documents::{position, position_after},
        pending::PendingResponses,
        project_reload::RELOAD,
        tcp::connected_streams,
    };
    use proxy_common::{encode_lsp, parse_lsp_content, LspReader};
    use std::{
        net::TcpStream,
        sync::{atomic::AtomicU64, Arc, Mutex},
    };

    const REPOSITORY_URI: &str = "file:///p/CustomerRepository.java";
    const REPOSITORY: &str = "package shop;\n\n\
        interface CustomerRepository extends JpaRepository<Customer, Long> {\n\
        \x20   List<Customer> findByEm\n\
        \x20   Optional<Cus\n\
        }\n";

    /// A [`JavaFiles`] whose server and editor are the test itself.
    struct Session {
        completions: JavaFiles<TcpStream>,
        server: LspReader<TcpStream>,
        editor: LspReader<TcpStream>,
        pending: Arc<PendingResponses>,
        output: Output,
    }

    impl Session {
        fn start() -> Self {
            let (to_server, server) = connected_streams();
            let (to_editor, editor) = connected_streams();
            let pending = Arc::new(PendingResponses::new());
            let channel = LspChannel {
                writer: Arc::new(Mutex::new(to_server)),
                pending: Arc::clone(&pending),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "test-".into(),
            };
            let output = Output::start_with_writer(to_editor);
            Self {
                completions: JavaFiles::new(channel, output.clone()),
                server: LspReader::new(server),
                editor: LspReader::new(editor),
                pending,
                output,
            }
        }

        /// Whether the proxy answers the editor's `message` itself.
        fn editor_sends(&self, message: Value) -> bool {
            self.completions
                .handle(&Incoming::new(encode_lsp(&message).as_bytes()))
        }

        fn open(&self, uri: &str, text: &str) -> bool {
            self.editor_sends(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": { "textDocument": { "uri": uri, "text": text } }
            }))
        }

        fn complete_after(&self, uri: &str, text: &str, marker: &str) -> bool {
            self.editor_sends(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "textDocument/completion",
                "params": {
                    "textDocument": { "uri": uri },
                    "position": position_after(text, marker)
                }
            }))
        }

        /// Answer the next request the proxy sends to the server; returns
        /// the request's method.
        fn server_answers(&mut self, answer: impl Fn(&Value) -> Value) -> String {
            let frame = self.server.read_message().unwrap().unwrap();
            let request = parse_lsp_content(&frame).unwrap();
            let result = answer(&request);
            let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result });
            assert!(self.pending.route(response).is_none());
            request["method"].as_str().unwrap().to_string()
        }

        fn editor_receives(&mut self) -> Value {
            parse_lsp_content(&self.editor.read_message().unwrap().unwrap()).unwrap()
        }

        fn received_labels(&mut self) -> Vec<String> {
            let response = self.editor_receives();
            assert_eq!(response["id"], json!(7));
            assert_eq!(response["result"]["isIncomplete"], json!(true));
            let items = response["result"]["items"].as_array().unwrap();
            let label = |item: &Value| item["label"].as_str().unwrap().to_string();
            items.iter().map(label).collect()
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.output.shutdown();
        }
    }

    /// What the server answers while a query method name is completed.
    fn repository_answer(request: &Value) -> Value {
        match request["method"].as_str() {
            Some("textDocument/definition") => {
                assert_eq!(request["params"]["position"], position(2, 51));
                json!([{ "targetUri": "file:///p/Customer.java" }])
            }
            Some("textDocument/documentSymbol") => {
                let uri = &request["params"]["textDocument"]["uri"];
                assert_eq!(uri, "file:///p/Customer.java");
                json!([{ "name": "Customer", "kind": 5, "children": [
                    { "name": "email", "kind": 8, "detail": ": String" },
                ] }])
            }
            Some("textDocument/completion") => {
                json!({ "isIncomplete": false, "items": [{ "label": "equals" }] })
            }
            other => panic!("unexpected request {other:?}"),
        }
    }

    #[test]
    fn a_query_method_gets_own_and_server_items() {
        let mut session = Session::start();
        assert!(!session.open(REPOSITORY_URI, REPOSITORY));
        assert!(session.complete_after(REPOSITORY_URI, REPOSITORY, "findByEm"));

        let mut methods: Vec<String> = (0..3)
            .map(|_| session.server_answers(repository_answer))
            .collect();
        methods.sort();
        assert_eq!(
            methods,
            [
                "textDocument/completion",
                "textDocument/definition",
                "textDocument/documentSymbol"
            ]
        );
        assert_eq!(session.received_labels(), ["findByEmail", "equals"]);
    }

    #[test]
    fn a_new_file_gets_templates_and_server_items() {
        let uri = "file:///p/src/main/java/shop/Order.java";
        let mut session = Session::start();
        session.open(uri, "cl");
        assert!(session.complete_after(uri, "cl", "cl"));
        for _ in 0..2 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("workspace/executeCommand") => {
                    assert_eq!(request["params"]["arguments"][0], json!(uri));
                    json!("package shop;\n\npublic class Order {\n\t|\n}")
                }
                _ => json!([{ "label": "class" }]),
            });
        }
        let response = session.editor_receives();
        let items = response["result"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0]["textEdit"]["newText"],
            json!("package shop;\n\npublic class Order {\n    $0\n\\}")
        );
        assert_eq!(items[0]["insertTextFormat"], json!(SNIPPET));
        assert_eq!(items[1], json!({ "label": "class" }));
    }

    #[test]
    fn javadoc_is_answered_without_the_server() {
        let uri = "file:///p/A.java";
        let text = "class A {\n    /** */\n    int twice(int x) { return 2 * x; }\n}\n";
        let mut session = Session::start();
        session.open(uri, text);
        assert!(session.complete_after(uri, text, "/**"));
        // The proxy asked the server nothing: the answer is already there.
        let response = session.editor_receives();
        assert_eq!(response["id"], json!(7));
        assert_eq!(response["result"]["isIncomplete"], json!(false));
        let items = response["result"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]["textEdit"]["newText"],
            json!("/**\n * $1\n *\n * @param x $2\n * @return $3\n */")
        );
        // Elsewhere in a comment, the server is asked as before.
        assert!(!session.complete_after(uri, text, "/*"));
    }

    fn code_action_request(uri: &str, only: Option<Value>) -> Value {
        let cursor = position(1, 9);
        let mut context = json!({ "diagnostics": [] });
        if let Some(only) = only {
            context["only"] = only;
        }
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": { "start": cursor, "end": cursor },
                "context": context
            }
        })
    }

    #[test]
    fn generated_code_actions_follow_the_servers() {
        let uri = "file:///p/A.java";
        let mut session = Session::start();
        session.open(uri, "class A {\n    int x;\n}\n");
        assert!(session.editor_sends(code_action_request(uri, None)));
        for _ in 0..3 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("intellij/relatedTests") => no_related_tests(),
                Some("textDocument/documentSymbol") => json!([{
                    "name": "A",
                    "kind": 5,
                    "range": { "start": position(0, 0), "end": position(2, 1) },
                    "selectionRange": { "start": position(0, 6), "end": position(0, 7) },
                    "children": [{
                        "name": "x",
                        "kind": 8,
                        "detail": ": int",
                        "range": { "start": position(1, 4), "end": position(1, 9) },
                        "selectionRange": { "start": position(1, 8), "end": position(1, 9) }
                    }]
                }]),
                Some("textDocument/codeAction") => json!([{ "title": "Organize imports" }]),
                other => panic!("unexpected request {other:?}"),
            });
        }
        let response = session.editor_receives();
        assert_eq!(response["id"], json!(7));
        let actions = response["result"].as_array().unwrap();
        assert_eq!(actions[0], json!({ "title": "Organize imports" }));
        assert_eq!(
            actions[1]["title"],
            json!("Generate getter and setter for 'x'")
        );
        let edit = &actions[1]["edit"]["changes"][uri][0];
        assert_eq!(edit["range"]["start"], position(2, 0));
        assert!(edit["newText"]
            .as_str()
            .unwrap()
            .contains("public int getX() {"));
    }

    fn class_a_symbols() -> Value {
        json!([{
            "name": "A",
            "kind": 5,
            "range": { "start": position(0, 0), "end": position(2, 1) },
            "selectionRange": { "start": position(0, 6), "end": position(0, 7) },
            "children": [{
                "name": "x",
                "kind": 8,
                "detail": ": int",
                "range": { "start": position(1, 4), "end": position(1, 9) },
                "selectionRange": { "start": position(1, 8), "end": position(1, 9) }
            }]
        }])
    }

    fn no_related_tests() -> Value {
        json!({ "isTest": false, "sourceName": "A", "targets": [] })
    }

    /// Answer the requests one code action request causes; returns their
    /// methods, sorted.
    fn answer_code_action(session: &mut Session, requests: usize) -> Vec<String> {
        let mut methods: Vec<String> = (0..requests)
            .map(|_| {
                session.server_answers(|request| match request["method"].as_str() {
                    Some("intellij/relatedTests") => no_related_tests(),
                    Some("textDocument/documentSymbol") => class_a_symbols(),
                    Some("textDocument/codeAction") => json!([]),
                    other => panic!("unexpected request {other:?}"),
                })
            })
            .collect();
        methods.sort();
        let response = session.editor_receives();
        assert_eq!(
            response["result"][0]["title"],
            json!("Generate getter and setter for 'x'")
        );
        methods
    }

    #[test]
    fn symbols_are_fetched_once_per_revision_of_a_file() {
        let uri = "file:///p/A.java";
        let mut session = Session::start();
        session.open(uri, "class A {\n    int x;\n}\n");
        assert!(session.editor_sends(code_action_request(uri, None)));
        assert_eq!(
            answer_code_action(&mut session, 3),
            [
                "intellij/relatedTests",
                "textDocument/codeAction",
                "textDocument/documentSymbol"
            ]
        );
        // The cursor moved, the file did not change: only the server's own
        // code actions are asked for.
        assert!(session.editor_sends(code_action_request(uri, None)));
        assert_eq!(
            answer_code_action(&mut session, 1),
            ["textDocument/codeAction"]
        );
        // A change makes the symbols stale. The tests of the class are not
        // looked up again.
        session.editor_sends(json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri },
                "contentChanges": [{ "text": "class A {\n    int x;\n}\n" }]
            }
        }));
        assert!(session.editor_sends(code_action_request(uri, None)));
        assert_eq!(
            answer_code_action(&mut session, 2),
            ["textDocument/codeAction", "textDocument/documentSymbol"]
        );
    }

    #[test]
    fn the_reload_comes_last_after_a_failed_import() {
        let uri = "file:///p/A.java";
        let mut session = Session::start();
        let to_server: Box<dyn Write + Send> = Box::new(std::io::sink());
        let reload = ProjectReload::new(
            LspChannel {
                writer: Arc::new(Mutex::new(to_server)),
                pending: Arc::new(PendingResponses::new()),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "test-".into(),
            },
            session.output.clone(),
        );
        reload.import_finished(true);
        session.completions.offer_reload(reload);
        session.open(uri, "class A {\n    int x;\n}\n");
        assert!(session.editor_sends(code_action_request(uri, None)));
        for _ in 0..3 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("intellij/relatedTests") => no_related_tests(),
                Some("textDocument/documentSymbol") => class_a_symbols(),
                Some("textDocument/codeAction") => json!([]),
                other => panic!("unexpected request {other:?}"),
            });
        }
        let response = session.editor_receives();
        let actions = response["result"].as_array().unwrap();
        assert_eq!(
            actions[0]["title"],
            json!("Generate getter and setter for 'x'")
        );
        assert_eq!(actions.last().unwrap()["title"], json!(RELOAD));
    }

    #[test]
    fn the_package_line_is_found_by_the_cursor() {
        let text = "// header\npackage shop;\n\nclass A {}\n";
        let at = |line: u64| json!({ "range": { "start": position(line, 0), "end": position(line, 0) } });
        assert!(is_package_line(text, &at(1)));
        assert!(!is_package_line(text, &at(0)));
        assert!(!is_package_line(text, &at(3)));
        assert!(!is_package_line(text, &at(9)));
        assert!(!is_package_line(text, &json!({})));
    }

    #[test]
    fn a_failed_lookup_of_the_tests_is_not_repeated_at_once() {
        let uri = "file:///p/A.java";
        let mut session = Session::start();
        session.open(uri, "class A {\n    int x;\n}\n");
        assert!(session.editor_sends(code_action_request(uri, None)));
        for _ in 0..3 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("intellij/relatedTests") => Value::Null,
                Some("textDocument/documentSymbol") => class_a_symbols(),
                Some("textDocument/codeAction") => json!([]),
                other => panic!("unexpected request {other:?}"),
            });
        }
        session.editor_receives();
        assert!(session.editor_sends(code_action_request(uri, None)));
        assert_eq!(
            answer_code_action(&mut session, 1),
            ["textDocument/codeAction"]
        );
    }

    #[test]
    fn the_tests_of_a_class_are_offered_and_opened() {
        let uri = "file:///p/src/main/java/A.java";
        let test_uri = "file:///p/src/test/java/ATest.java";
        let test_name = json!({ "start": position(2, 13), "end": position(2, 18) });
        let mut session = Session::start();
        session.open(uri, "class A {\n    int x;\n}\n");
        assert!(session.editor_sends(code_action_request(uri, None)));
        for _ in 0..3 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("intellij/relatedTests") => {
                    assert_eq!(request["params"]["position"], position(0, 6));
                    json!({ "isTest": false, "sourceName": "A", "targets": [
                        { "uri": test_uri, "range": test_name }
                    ] })
                }
                Some("textDocument/documentSymbol") => class_a_symbols(),
                Some("textDocument/codeAction") => json!([]),
                other => panic!("unexpected request {other:?}"),
            });
        }
        let response = session.editor_receives();
        let go_to_test = response["result"].as_array().unwrap().last().unwrap();
        assert_eq!(go_to_test["title"], json!("Go to test ATest"));

        let command = &go_to_test["command"];
        assert!(session.editor_sends(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "workspace/executeCommand",
            "params": { "command": command["command"], "arguments": command["arguments"] }
        })));
        let shown = session.editor_receives();
        assert_eq!(shown["method"], json!("window/showDocument"));
        assert!(shown["id"].as_str().unwrap().starts_with("test-show-"));
        assert_eq!(
            shown["params"],
            json!({ "uri": test_uri, "takeFocus": true, "selection": test_name })
        );
        assert_eq!(
            session.editor_receives(),
            json!({ "jsonrpc": "2.0", "id": 8, "result": null })
        );
    }

    const TASK_URI: &str = "file:///p/Task.java";
    const TASK: &str = "import java.util.concurrent.Callable;\n\n\
        class Task implements Callable<List<String>> {\n\
        }\n";

    fn implement_request(only: Option<Value>) -> Value {
        let name = json!({ "start": position(2, 6), "end": position(2, 10) });
        let mut request = code_action_request(TASK_URI, only);
        request["params"]["range"] = name.clone();
        request["params"]["context"]["diagnostics"] = json!([{
            "range": name,
            "severity": 1,
            "code": implement_methods::MISSING_METHOD,
            "message": "Class 'Task' must either be declared abstract or implement abstract method 'call()' in 'Callable'"
        }]);
        request
    }

    /// What the server answers while the quick fix is built: completion at
    /// the end of the class offers `call()` (to implement), `toString()`
    /// (to override) and a type.
    fn task_answer(request: &Value) -> Value {
        match request["method"].as_str() {
            Some("textDocument/codeAction") => json!([{ "title": "Make 'Task' abstract" }]),
            Some("textDocument/documentSymbol") => json!([]),
            Some("textDocument/completion") => {
                assert_eq!(request["params"]["position"], position(3, 0));
                json!({ "isIncomplete": true, "items": [
                    { "label": "String", "kind": 7, "data": 1 },
                    { "label": "public List<String> call() {...}", "kind": 2, "data": 2 },
                    { "label": "public String toString() {...}", "kind": 2, "data": 3 }
                ] })
            }
            Some("completionItem/resolve") => match request["params"]["data"].as_u64() {
                Some(2) => json!({
                    "label": "public List<String> call() {...}",
                    "insertTextFormat": SNIPPET,
                    "textEdit": {
                        "range": { "start": position(3, 0), "end": position(3, 0) },
                        "newText": "@Override\npublic List<String> call() throws Exception {\n    return List.of();$0\n}"
                    },
                    "additionalTextEdits": [{
                        "range": { "start": position(0, 0), "end": position(0, 0) },
                        "newText": "import java.util.List;\n"
                    }]
                }),
                Some(3) => json!({
                    "label": "public String toString() {...}",
                    "insertText": "@Override\npublic String toString() {\n    return super.toString();\n}"
                }),
                other => panic!("unexpected resolve of {other:?}"),
            },
            other => panic!("unexpected request {other:?}"),
        }
    }

    #[test]
    fn missing_methods_are_implemented_from_the_servers_completion() {
        let mut session = Session::start();
        session.open(TASK_URI, TASK);
        // Only quick fixes: neither the symbols nor the tests are asked for.
        let quick_fixes = Some(json!(["quickfix"]));
        assert!(session.editor_sends(implement_request(quick_fixes.clone())));
        let mut methods: Vec<String> = (0..4)
            .map(|_| session.server_answers(task_answer))
            .collect();
        methods.sort();
        assert_eq!(
            methods,
            [
                "completionItem/resolve",
                "completionItem/resolve",
                "textDocument/codeAction",
                "textDocument/completion"
            ]
        );
        let response = session.editor_receives();
        let actions = response["result"].as_array().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["title"], json!("Make 'Task' abstract"));
        assert_eq!(actions[1]["title"], json!("Add unimplemented methods"));
        assert_eq!(actions[1]["kind"], json!("quickfix"));
        let edits = actions[1]["edit"]["changes"][TASK_URI].as_array().unwrap();
        assert_eq!(edits[0]["newText"], json!("import java.util.List;\n"));
        assert_eq!(edits[0]["range"]["start"], position(0, 0));
        assert_eq!(
            edits[1]["newText"],
            json!("    @Override\n    public List<String> call() throws Exception {\n        // TODO Auto-generated method stub\n        throw new UnsupportedOperationException(\"Unimplemented method 'call'\");\n    }\n")
        );
        assert_eq!(edits[1]["range"]["start"], position(3, 0));

        // The cursor rests on the class again: the answer is kept.
        assert!(session.editor_sends(implement_request(quick_fixes.clone())));
        assert_eq!(
            session.server_answers(task_answer),
            "textDocument/codeAction"
        );
        let again = session.editor_receives();
        assert_eq!(
            again["result"][1]["title"],
            json!("Add unimplemented methods")
        );

        // Another file changed, maybe the interface: the server is asked
        // again.
        session.open("file:///p/Other.java", "interface Other {}\n");
        assert!(session.editor_sends(implement_request(quick_fixes)));
        let asked = (0..4)
            .map(|_| session.server_answers(task_answer))
            .filter(|method| method == "textDocument/completion")
            .count();
        assert_eq!(asked, 1);
        session.editor_receives();
    }

    #[test]
    fn no_quick_fix_without_methods_to_implement() {
        let mut session = Session::start();
        session.open(TASK_URI, TASK);
        assert!(session.editor_sends(implement_request(Some(json!(["quickfix"])))));
        for _ in 0..2 {
            session.server_answers(|request| match request["method"].as_str() {
                Some("textDocument/completion") => json!([{ "label": "String" }]),
                _ => json!([{ "title": "Make 'Task' abstract" }]),
            });
        }
        let response = session.editor_receives();
        assert_eq!(response["result"].as_array().unwrap().len(), 1);
    }

    /// The server's answers for a class offered `m0()` to `m{count - 1}()`;
    /// the last item writes the same method as the first.
    fn many_methods_answer(count: u64, failing: Option<u64>) -> impl Fn(&Value) -> Value {
        move |request: &Value| match request["method"].as_str() {
            Some("textDocument/completion") => {
                let items: Vec<Value> = (0..count)
                    .map(|i| json!({ "label": format!("public void m{i}() {{...}}"), "data": i }))
                    .collect();
                json!(items)
            }
            Some("completionItem/resolve") => {
                let data = request["params"]["data"].as_u64().unwrap();
                if Some(data) == failing {
                    return json!("fail");
                }
                let name = if data == count - 1 { 0 } else { data };
                json!({ "insertText": format!("@Override\npublic void m{name}() {{\n}}") })
            }
            _ => json!([]),
        }
    }

    /// Answer the next request, or fail it with an error when `answer`
    /// gives `"fail"`.
    fn answer_or_fail(session: &mut Session, answer: &impl Fn(&Value) -> Value) -> String {
        let frame = session.server.read_message().unwrap().unwrap();
        let request = parse_lsp_content(&frame).unwrap();
        let result = answer(&request);
        let response = if result == json!("fail") {
            json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "x" } })
        } else {
            json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
        };
        assert!(session.pending.route(response).is_none());
        request["method"].as_str().unwrap().to_string()
    }

    #[test]
    fn many_methods_are_resolved_in_order_and_added_once() {
        let mut session = Session::start();
        session.open(TASK_URI, TASK);
        let quick_fixes = Some(json!(["quickfix"]));
        assert!(session.editor_sends(implement_request(quick_fixes)));
        let answer = many_methods_answer(30, None);
        // The code action, the completion and one resolve per item, all
        // answered although only a few are open at a time.
        for _ in 0..32 {
            answer_or_fail(&mut session, &answer);
        }
        let response = session.editor_receives();
        let action = &response["result"][0];
        assert_eq!(action["title"], json!("Add unimplemented methods"));
        let edits = action["edit"]["changes"][TASK_URI].as_array().unwrap();
        let text = edits[0]["newText"].as_str().unwrap();
        let names: Vec<&str> = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("public void "))
            .collect();
        let expected: Vec<String> = (0..29).map(|i| format!("m{i}() {{")).collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn an_answer_with_a_failed_resolve_is_not_kept() {
        let mut session = Session::start();
        session.open(TASK_URI, TASK);
        let quick_fixes = Some(json!(["quickfix"]));
        let answer = many_methods_answer(3, Some(1));
        for _ in 0..2 {
            assert!(session.editor_sends(implement_request(quick_fixes.clone())));
            let mut methods: Vec<String> = (0..5)
                .map(|_| answer_or_fail(&mut session, &answer))
                .collect();
            methods.sort();
            // Asked again the second time: the first answer missed `m1()`.
            assert_eq!(
                methods,
                [
                    "completionItem/resolve",
                    "completionItem/resolve",
                    "completionItem/resolve",
                    "textDocument/codeAction",
                    "textDocument/completion"
                ]
            );
            let response = session.editor_receives();
            assert_eq!(
                response["result"][0]["title"],
                json!("Add unimplemented methods")
            );
        }
    }

    #[test]
    fn symbols_of_a_changed_or_closed_file_are_not_kept() {
        let cache = SymbolCache::default();
        let uri = "file:///p/A.java";
        cache.changed(uri, false);
        let revision = cache.revision(uri);
        cache.store(uri, revision, Arc::new(json!([])));
        assert!(cache.get(uri, revision).is_some());
        // Symbols that arrive after a change belong to the old text.
        cache.changed(uri, false);
        cache.store(uri, revision, Arc::new(json!([])));
        assert!(cache.get(uri, cache.revision(uri)).is_none());
        cache.changed(uri, true);
        cache.store(uri, cache.revision(uri), Arc::new(json!([])));
        assert!(cache.state.lock().unwrap().cached.is_empty());
        assert!(cache.state.lock().unwrap().revisions.is_empty());
    }

    #[test]
    fn code_actions_the_proxy_has_no_part_in_go_to_the_server() {
        let uri = "file:///p/A.java";
        let session = Session::start();
        // The file is not open, so its text is unknown.
        assert!(!session.editor_sends(code_action_request(uri, None)));
        session.open(uri, "class A {\n    int x;\n}\n");
        // On save the editor asks for one kind only.
        let on_save = Some(json!(["source.organizeImports"]));
        assert!(!session.editor_sends(code_action_request(uri, on_save)));
        assert!(session.editor_sends(code_action_request(uri, Some(json!(["source"])))));
    }

    #[test]
    fn code_actions_survive_a_server_that_does_not_answer() {
        assert_eq!(
            with_actions(Value::Null, vec![json!({ "title": "ours" })]),
            json!([{ "title": "ours" }])
        );
        assert_eq!(with_actions(json!({ "error": 1 }), Vec::new()), json!([]));
    }

    #[test]
    fn the_server_failing_still_yields_own_items() {
        let text = REPOSITORY.replace("findByEm", "fin");
        let mut session = Session::start();
        session.open(REPOSITORY_URI, &text);
        assert!(session.complete_after(REPOSITORY_URI, &text, "List<Customer> fin"));
        // Null stands for an error or a timeout: there is no result.
        for _ in 0..2 {
            session.server_answers(|_| Value::Null);
        }
        assert_eq!(session.received_labels()[0], "findBy");
    }

    #[test]
    fn other_completions_and_unknown_files_go_to_the_server() {
        let session = Session::start();
        assert!(!session.complete_after(REPOSITORY_URI, REPOSITORY, "findByEm"));
        session.open(REPOSITORY_URI, REPOSITORY);
        assert!(!session.complete_after(REPOSITORY_URI, REPOSITORY, "Optional<Cus"));
        assert!(session.complete_after(REPOSITORY_URI, REPOSITORY, "findByEm"));
    }

    #[test]
    fn own_items_are_resolved_by_the_proxy() {
        let mut session = Session::start();
        let item = own_item(0, "findByEmail", 2, PLAIN_TEXT);
        assert!(session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 9, "method": "completionItem/resolve", "params": item
        })));
        assert_eq!(
            session.editor_receives(),
            json!({ "jsonrpc": "2.0", "id": 9, "result": item })
        );
        // The server's items are its own, whatever they mention.
        assert!(!session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 10, "method": "completionItem/resolve",
            "params": { "label": ITEM_MARKER, "data": 3 }
        })));
    }

    #[test]
    fn a_file_that_mentions_the_marker_is_still_tracked() {
        let text = REPOSITORY.replace("package shop;", &format!("// {ITEM_MARKER}"));
        let session = Session::start();
        assert!(!session.open(REPOSITORY_URI, &text));
        assert!(session.complete_after(REPOSITORY_URI, &text, "findByEm"));
    }

    #[test]
    fn own_items_come_before_the_servers() {
        let ours = vec![json!({ "label": "findByEmail" })];
        let list = merged(
            json!({ "isIncomplete": false, "itemDefaults": { "x": 1 }, "items": [{ "label": "equals" }] }),
            ours.clone(),
        );
        assert_eq!(
            list,
            json!({
                "isIncomplete": true,
                "itemDefaults": { "x": 1 },
                "items": [{ "label": "findByEmail" }, { "label": "equals" }]
            })
        );
        let from_array = merged(json!([{ "label": "equals" }]), ours.clone());
        assert_eq!(from_array["items"].as_array().unwrap().len(), 2);
        // A failed or empty server answer still yields the proxy's items.
        let alone = merged(Value::Null, ours);
        assert_eq!(alone["items"][0]["label"], json!("findByEmail"));
        assert_eq!(own_item(1, "x", 2, PLAIN_TEXT)["sortText"], json!(" 0001"));
    }

    #[test]
    fn only_java_text_messages_are_parsed() {
        let completion = br#"{"method":"textDocument/completion","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let hover = br#"{"method":"textDocument/hover","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let xml = br#"{"method":"textDocument/completion","params":{"textDocument":{"uri":"file:///pom.xml"}}}"#;
        let action = br#"{"method":"textDocument/codeAction","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let diagnostic = br#"{"method":"textDocument/diagnostic","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let concerns = |raw: &[u8]| may_concern_java_text(&Incoming::new(raw));
        assert!(concerns(completion));
        assert!(concerns(action));
        assert!(concerns(diagnostic));
        assert!(!concerns(hover));
        assert!(!concerns(xml));
        // Files extracted from libraries belong to the server under
        // another name.
        let library = format!(
            r#"{{"method":"textDocument/completion","params":{{"textDocument":{{"uri":"file:///tmp/{LIBRARY_SOURCES_DIR}/x/R.java"}}}}}}"#
        );
        assert!(!concerns(library.as_bytes()));
    }

    #[test]
    fn diagnostic_requests_go_to_the_server_and_get_the_todo_comments() {
        let mut session = Session::start();
        assert!(session.completions.report_todo_comments(&[]).is_none());
        let todo = session
            .completions
            .report_todo_comments(&["TODO".to_string()])
            .unwrap();
        let uri = "file:///p/A.java";
        assert!(!session.open(uri, "class A {} // TODO split\n"));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/diagnostic",
            "params": { "textDocument": { "uri": uri } }
        });
        assert!(!session.editor_sends(request), "the server answers");

        let mut answer =
            json!({ "jsonrpc": "2.0", "id": 11, "result": { "kind": "full", "items": [] } });
        assert!(todo.may_concern(encode_lsp(&answer).as_bytes()));
        assert!(todo.complete(&mut answer));
        assert_eq!(answer["result"]["items"][0]["message"], json!("TODO split"));
    }
}
