//! Go to test and back: code actions that open the tests of a class, or the
//! class a test tests.
//!
//! The server finds them with `intellij/relatedTests` (what JetBrains' VS
//! Code extension calls for "Go to Test"): for the outermost class at a
//! position it answers whether that class is a test (`isTest`) and where
//! its tests or its tested classes are (`targets`). Zed has no command for
//! this, so the proxy offers each target as a code action. Choosing one
//! runs a command only the proxy knows, which asks the editor to open the
//! target (`window/showDocument`). Zed runs a command of a code action only
//! when the server names it in its `initialize` result, so the proxy adds
//! its command there.
//!
//! Zed asks for code actions whenever the cursor rests. The server's answer
//! is kept for a few seconds per class: moving the cursor through a file or
//! typing in it asks the server once, and a test created meanwhile is still
//! found soon after.

use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use proxy_common::{contains_subslice, file_uri_to_path};
use serde_json::{json, Value};

use crate::{
    document_symbols::{self as symbols, Position},
    incoming::Incoming,
    output::Output,
};
use proxy_common::side_channel::LspChannel;

const RELATED_TESTS: &str = "intellij/relatedTests";
/// The command of the proxy's code actions. The server does not know it.
pub const OPEN_COMMAND: &str = "javaLspProxy.openRelatedTest";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an answer of the server is used for the same class.
const KEEP_FOR: Duration = Duration::from_secs(10);

/// The server's answers, per file.
#[derive(Clone, Default)]
pub struct RelatedTests {
    cache: Arc<Mutex<HashMap<String, Cached>>>,
}

struct Cached {
    class: String,
    fetched: Instant,
    answer: Arc<Value>,
}

/// The type the server is asked about.
#[derive(Debug, PartialEq)]
struct Subject<'a> {
    name: &'a str,
    /// Where its name starts.
    position: Position,
}

impl RelatedTests {
    /// The code actions that open the tests of the class at the cursor of a
    /// `textDocument/codeAction` request with `params`, or the classes it
    /// tests. `symbols` are those of the file `uri`.
    pub fn actions<W: Write>(
        &self,
        channel: &LspChannel<W>,
        uri: &str,
        symbols: &Value,
        params: &Value,
    ) -> Vec<Value> {
        if !may_offer(params) {
            return Vec::new();
        }
        let cursor = params.pointer("/range/start").and_then(symbols::position);
        let Some(subject) = subject(symbols, cursor) else {
            return Vec::new();
        };
        let answer = self.fetch(channel, uri, &subject);
        actions_for(&answer)
    }

    fn fetch<W: Write>(&self, channel: &LspChannel<W>, uri: &str, subject: &Subject) -> Arc<Value> {
        if let Some(answer) = self.cached(uri, subject.name) {
            return answer;
        }
        let (line, character) = subject.position;
        let mut response = channel.send_request(
            RELATED_TESTS.into(),
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character }
            }),
            LOOKUP_TIMEOUT,
        );
        let answer = Arc::new(response["result"].take());
        // Errors and timeouts are kept too: the code actions wait for this
        // answer, so a busy server is not asked again each time the cursor
        // rests.
        self.store(uri, subject.name, Arc::clone(&answer));
        answer
    }

    fn cached(&self, uri: &str, class: &str) -> Option<Arc<Value>> {
        let cache = self.cache.lock().unwrap();
        let cached = cache.get(uri)?;
        let is_current = cached.class == class && cached.fetched.elapsed() < KEEP_FOR;
        is_current.then(|| Arc::clone(&cached.answer))
    }

    fn store(&self, uri: &str, class: &str, answer: Arc<Value>) {
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|_, cached| cached.fetched.elapsed() < KEEP_FOR);
        let cached = Cached {
            class: class.to_string(),
            fetched: Instant::now(),
            answer,
        };
        cache.insert(uri.to_string(), cached);
    }
}

/// Whether a `textDocument/codeAction` request may get these actions. They
/// have no kind, so a request for some kinds only (`context.only`, as on
/// save) does not.
pub fn may_offer(params: &Value) -> bool {
    params.pointer("/context/only").is_none()
}

/// What to ask the server about. It looks for the outermost class at a
/// position, so the type the cursor is in, or the file's first type when
/// the cursor is outside of them (on an import).
fn subject(symbols: &Value, cursor: Option<Position>) -> Option<Subject<'_>> {
    let types: Vec<&Value> = symbols
        .as_array()?
        .iter()
        .filter(|symbol| symbols::kind(symbol).is_some_and(symbols::is_type_kind))
        .collect();
    let at_cursor = cursor.and_then(|cursor| {
        types
            .iter()
            .find(|symbol| symbols::contains(symbol, cursor))
    });
    let subject = at_cursor.or(types.first())?;
    let name_start = subject.pointer("/selectionRange/start")?;
    Some(Subject {
        name: symbols::name(subject)?,
        position: symbols::position(name_start)?,
    })
}

/// One code action per target of the server's answer that is a file.
fn actions_for(answer: &Value) -> Vec<Value> {
    let is_test = answer["isTest"].as_bool().unwrap_or(false);
    let Some(targets) = answer["targets"].as_array() else {
        return Vec::new();
    };
    targets
        .iter()
        .filter_map(|target| action(target, is_test))
        .collect()
}

fn action(target: &Value, is_test: bool) -> Option<Value> {
    let path = file_uri_to_path(target["uri"].as_str()?)?;
    let name = path.file_stem()?.to_str()?;
    let title = if is_test {
        format!("Go to tested class {name}")
    } else {
        format!("Go to test {name}")
    };
    Some(json!({
        "title": title,
        "command": { "title": title, "command": OPEN_COMMAND, "arguments": [target] }
    }))
}

/// Editor → server: run the proxy's command, which asks the editor to open
/// the target it carries. Returns whether `incoming` was that command.
pub fn open<W>(channel: &LspChannel<W>, output: &Output, incoming: &Incoming) -> bool {
    if !incoming.mentions(OPEN_COMMAND.as_bytes()) {
        return false;
    }
    let Some(message) = incoming.message() else {
        return false;
    };
    let is_open = message["method"] == "workspace/executeCommand"
        && message["params"]["command"] == OPEN_COMMAND;
    let Some(id) = message.get("id").filter(|_| is_open) else {
        return false;
    };
    if let Some(params) = show_document(&message["params"]["arguments"][0]) {
        output.send_value(&json!({
            "jsonrpc": "2.0",
            "id": channel.next_id("show"),
            "method": "window/showDocument",
            "params": params
        }));
    }
    output.send_value(&json!({ "jsonrpc": "2.0", "id": id, "result": null }))
}

/// The `window/showDocument` parameters that open `target`. Only a file is
/// opened, as only files are offered.
fn show_document(target: &Value) -> Option<Value> {
    let uri = target["uri"].as_str()?;
    file_uri_to_path(uri)?;
    let mut params = json!({ "uri": uri, "takeFocus": true });
    if target["range"].is_object() {
        params["selection"] = target["range"].clone();
    }
    Some(params)
}

/// Whether a raw server message may be the `initialize` result.
pub fn may_declare(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"capabilities\"")
}

/// Server → editor: add the proxy's command to those the server names in
/// its `initialize` result. Returns whether `message` changed.
pub fn declare_command(message: &mut Value) -> bool {
    add_command(message, OPEN_COMMAND)
}

/// Add `command` to those the server names in its `initialize` result.
/// Returns whether `message` changed.
pub fn add_command(message: &mut Value, command: &str) -> bool {
    let Some(capabilities) = message
        .pointer_mut("/result/capabilities")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let provider = capabilities
        .entry("executeCommandProvider")
        .or_insert_with(|| json!({}));
    let Some(commands) = provider
        .as_object_mut()
        .map(|provider| provider.entry("commands").or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    if commands.iter().any(|named| named == command) {
        return false;
    }
    commands.push(json!(command));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;

    fn type_symbol(name: &str, start_line: u64, end_line: u64) -> Value {
        json!({
            "name": name,
            "kind": symbols::CLASS,
            "range": { "start": position(start_line, 0), "end": position(end_line, 1) },
            "selectionRange": { "start": position(start_line, 13), "end": position(start_line, 16) }
        })
    }

    #[test]
    fn the_server_is_asked_about_the_type_at_the_cursor_or_the_first_one() {
        let symbols = json!([type_symbol("Cart", 2, 5), type_symbol("Item", 7, 9)]);
        let cart = Subject {
            name: "Cart",
            position: (2, 13),
        };
        let item = Subject {
            name: "Item",
            position: (7, 13),
        };
        assert_eq!(
            subject(&symbols, Some((8, 4))),
            Some(item),
            "the cursor is in the second type"
        );
        assert_eq!(
            subject(&symbols, Some((0, 0))).as_ref(),
            Some(&cart),
            "the cursor is on the package line"
        );
        assert_eq!(subject(&symbols, None), Some(cart));
        let no_types = json!([{ "name": "x", "kind": symbols::FIELD }]);
        assert_eq!(subject(&no_types, Some((0, 0))), None);
        assert_eq!(subject(&Value::Null, Some((0, 0))), None);
    }

    #[test]
    fn an_answer_is_kept_for_its_class() {
        let related = RelatedTests::default();
        let uri = "file:///p/Cart.java";
        assert!(related.cached(uri, "Cart").is_none());
        related.store(uri, "Cart", Arc::new(json!({ "isTest": true })));
        assert_eq!(
            related.cached(uri, "Cart").as_deref(),
            Some(&json!({ "isTest": true }))
        );
        assert!(related.cached(uri, "Item").is_none(), "another class");
        assert!(related.cached("file:///p/Item.java", "Cart").is_none());
    }

    #[test]
    fn only_files_are_opened() {
        let name = json!({ "start": position(3, 13), "end": position(3, 21) });
        let uri = "file:///p/src/test/java/shop/CartTest.java";
        assert_eq!(
            show_document(&json!({ "uri": uri, "range": name })),
            Some(json!({ "uri": uri, "takeFocus": true, "selection": name }))
        );
        assert_eq!(
            show_document(&json!({ "uri": uri })),
            Some(json!({ "uri": uri, "takeFocus": true }))
        );
        assert_eq!(
            show_document(&json!({ "uri": "https://example.com/" })),
            None
        );
        assert_eq!(show_document(&json!({ "uri": 3 })), None);
        assert_eq!(show_document(&Value::Null), None);
    }

    #[test]
    fn each_target_is_an_action_named_after_its_class() {
        let target = |uri: &str| json!({ "uri": uri, "range": { "start": position(3, 13), "end": position(3, 21) } });
        let tests = json!({
            "isTest": false,
            "sourceName": "Cart",
            "targets": [
                target("file:///p/src/test/java/shop/CartTest.java"),
                target("file:///p/src/test/java/shop/CartIT.java"),
                target("jar:file:///m/lib.jar!/shop/CartSpec.class"),
            ]
        });
        let actions = actions_for(&tests);
        let titles: Vec<&str> = actions
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["Go to test CartTest", "Go to test CartIT"]);
        assert_eq!(actions[0]["command"]["command"], json!(OPEN_COMMAND));
        assert_eq!(
            actions[0]["command"]["arguments"][0],
            target("file:///p/src/test/java/shop/CartTest.java")
        );

        let subject = json!({
            "isTest": true,
            "targets": [target("file:///p/src/main/java/shop/Cart.java")]
        });
        assert_eq!(
            actions_for(&subject)[0]["title"],
            json!("Go to tested class Cart")
        );
        assert!(actions_for(&json!({ "isTest": false, "targets": [] })).is_empty());
        assert!(actions_for(&Value::Null).is_empty());
    }

    #[test]
    fn only_requests_for_all_kinds_get_the_actions() {
        assert!(may_offer(&json!({ "context": { "diagnostics": [] } })));
        assert!(!may_offer(&json!({ "context": { "only": ["source"] } })));
    }

    #[test]
    fn the_command_is_added_to_the_servers() {
        let mut initialize = json!({ "id": 0, "result": { "capabilities": {
            "executeCommandProvider": { "commands": ["start_debug_server"] }
        } } });
        assert!(declare_command(&mut initialize));
        assert_eq!(
            initialize["result"]["capabilities"]["executeCommandProvider"]["commands"],
            json!(["start_debug_server", OPEN_COMMAND])
        );
        assert!(!declare_command(&mut initialize), "named once");

        let mut without_commands = json!({ "id": 0, "result": { "capabilities": {} } });
        assert!(declare_command(&mut without_commands));
        assert_eq!(
            without_commands["result"]["capabilities"]["executeCommandProvider"],
            json!({ "commands": [OPEN_COMMAND] })
        );

        let mut other = json!({ "id": 3, "result": [] });
        assert!(!declare_command(&mut other));
    }
}
