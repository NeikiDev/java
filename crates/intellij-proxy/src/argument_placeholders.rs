//! IntelliJ mode: the parameter names of a method chosen from the
//! completion list, as placeholders between its parentheses.
//!
//! JDTLS inserts `findByName(${1:firstName}, ${2:lastName})` for a method
//! (its `java.completion.guessMethodArguments`), so `tab` moves from one
//! argument to the next. The IntelliJ server inserts empty parentheses, but
//! it names the parameters in each item's `labelDetails.detail`
//! (`(String firstName, String lastName)`). The proxy builds the snippet
//! from them, in completion lists and in resolved items: the editor takes a
//! resolved item's text over the one it had.
//!
//! Only text that ends in the method's name and empty parentheses is
//! rewritten (`find()`, `find($0);`, `new Customer()`). Anything else (a
//! method reference, an overriding method with its body, a call whose
//! parentheses are already in the document) is left as the server sent it.
//!
//! A resolved item may lack what the list item had (its `labelDetails`, its
//! text, its `insertTextFormat`). The editor replaces the list item with it,
//! so [`PendingResolves`] keeps the item the editor asked to resolve and
//! fills those gaps from it.

use std::sync::{Arc, Mutex, MutexGuard};

use proxy_common::{contains_subslice, raw_has_id};
use serde_json::Value;

use crate::{
    completions::completion_items,
    incoming::Incoming,
    method_items::{
        default_format, is_callable, is_identifier_char, is_snippet, resolve_request,
        split_empty_parentheses, PendingRequests, SNIPPET, TEXT_FIELDS,
    },
};

/// The fields of a resolved item that belong together: its text and how to
/// read it.
const TEXT_KEYS: [&str; 4] = ["textEdit", "textEditText", "insertText", "insertTextFormat"];

/// Editor → server `completionItem/resolve` requests for methods, by
/// request id, until the server answers them.
#[derive(Clone, Default)]
pub struct PendingResolves(Arc<Mutex<PendingRequests>>);

impl PendingResolves {
    fn pending(&self) -> MutexGuard<'_, PendingRequests> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Editor → server: keep the item of a resolve request for a method.
    pub fn remember(&self, incoming: &Incoming) {
        let Some((id, item)) = resolve_request(incoming) else {
            return;
        };
        if item.get("labelDetails").is_some() {
            self.pending().insert(id, item.clone());
        }
    }

    /// Whether a raw server message may answer a kept request. Checked
    /// before parsing.
    pub fn may_answer(&self, raw: &[u8]) -> bool {
        raw_has_id(raw) && !self.pending().is_empty()
    }

    /// The item of the request a server response answers, if it was kept.
    /// It is kept no longer.
    pub fn take(&self, message: &Value) -> Option<Value> {
        if message.get("method").is_some() {
            return None;
        }
        self.pending().remove(message.get("id")?)
    }
}

/// Server → editor: fill what a resolved item lacks from the item the
/// editor asked to resolve, so [`add_to`] can rewrite it like the list item
/// and the editor does not read a snippet as plain text. Returns whether
/// anything changed.
pub fn complete_resolved(message: &mut Value, requested: &Value) -> bool {
    let Some(result) = message
        .get_mut("result")
        .filter(|result| result.is_object())
    else {
        return false;
    };
    let mut changed = false;
    for key in ["labelDetails", "kind"] {
        if result.get(key).is_none() {
            if let Some(value) = requested.get(key) {
                result[key] = value.clone();
                changed = true;
            }
        }
    }
    let has_text = TEXT_FIELDS
        .iter()
        .any(|pointer| result.pointer(pointer).is_some());
    // No text of its own: the editor keeps the text it has, so it must keep
    // reading it the same way. Text sent back unchanged goes with the
    // format the editor had too.
    let keys: &[&str] = if !has_text {
        &TEXT_KEYS
    } else if TEXT_FIELDS.iter().any(|pointer| {
        requested
            .pointer(pointer)
            .is_some_and(|text| result.pointer(pointer) == Some(text))
    }) {
        &["insertTextFormat"]
    } else {
        &[]
    };
    let Some(result) = result.as_object_mut() else {
        return changed;
    };
    for &key in keys {
        match requested.get(key) {
            Some(value) if result.get(key) != Some(value) => {
                result.insert(key.to_string(), value.clone());
                changed = true;
            }
            Some(_) => {}
            None => changed |= result.remove(key).is_some(),
        }
    }
    changed
}

/// Whether a raw server message may hold completion items with parameter
/// names. Checked before parsing, since most messages do not.
pub fn may_concern(raw: &[u8]) -> bool {
    contains_subslice(raw, b"\"labelDetails\"")
}

/// Server → editor: put the parameter names between the parentheses of
/// each method in a completion response (a list or a resolved item).
/// Returns whether anything changed.
pub fn add_to(message: &mut Value) -> bool {
    if message.get("method").is_some() {
        return false;
    }
    if message.pointer("/result/label").is_some() {
        return add_to_item(&mut message["result"], None);
    }
    let default_format = default_format(message);
    let Some(items) = completion_items(message) else {
        return false;
    };
    // Every item, not only up to the first one that changes.
    let mut changed = false;
    for item in items {
        changed |= add_to_item(item, default_format);
    }
    changed
}

fn add_to_item(item: &mut Value, default_format: Option<u64>) -> bool {
    if !is_callable(item) {
        return false;
    }
    let Some(names) = item
        .pointer("/labelDetails/detail")
        .and_then(Value::as_str)
        .and_then(parameter_names)
    else {
        return false;
    };
    let Some(name) = item
        .get("label")
        .and_then(Value::as_str)
        .and_then(callee_name)
    else {
        return false;
    };
    let is_snippet = is_snippet(item, default_format);

    let mut replacements = Vec::new();
    let mut rewritten = false;
    for pointer in TEXT_FIELDS {
        let Some(text) = item.pointer(pointer).and_then(Value::as_str) else {
            continue;
        };
        match with_placeholders(text, name, &names, is_snippet) {
            Some(new_text) => {
                rewritten = true;
                replacements.push((pointer, new_text));
            }
            None if is_snippet => {}
            // Read as a snippet from now on, so it must be escaped.
            None => replacements.push((pointer, escape(text))),
        }
    }
    if !rewritten {
        return false;
    }
    for (pointer, new_text) in replacements {
        if let Some(field) = item.pointer_mut(pointer) {
            *field = Value::String(new_text);
        }
    }
    item["insertTextFormat"] = SNIPPET.into();
    true
}

/// The parameter names in a method's `labelDetails.detail`:
/// `(String firstName, List<Map<K, V>> rows)` gives `firstName` and `rows`.
/// A constructor's detail starts with its package
/// (` dev.example(String name)`). `None` for no parameters, and when a
/// parameter has no name, as in `(String, int)`. A receiver parameter
/// (`Customer this`) is not an argument and is left out.
fn parameter_names(detail: &str) -> Option<Vec<String>> {
    let (before, inner) = detail.split_once('(')?;
    // A space before the `(` is no package: `Foo (default package)`.
    if before.ends_with(char::is_whitespace) && !before.trim().is_empty() {
        return None;
    }
    let mut parameters = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let mut end = None;
    for (index, ch) in inner.char_indices() {
        match ch {
            '(' | '<' | '[' => depth += 1,
            ')' if depth == 0 => {
                end = Some(index);
                break;
            }
            ')' | '>' | ']' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                parameters.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parameters.push(&inner[start..end?]);
    if parameters.len() == 1 && parameters[0].trim().is_empty() {
        return None;
    }
    let mut names = Vec::new();
    for parameter in parameters {
        let mut words = parameter.split_whitespace();
        let name = words.next_back()?;
        // A type before the name; a lone word is a type without a name.
        words.next_back()?;
        if name == "this" || name.ends_with(".this") {
            continue;
        }
        if !is_identifier(name) {
            return None;
        }
        names.push(name.to_string());
    }
    (!names.is_empty()).then_some(names)
}

/// The method's name in its label: the label up to a `(` or `<`.
fn callee_name(label: &str) -> Option<&str> {
    let name = label.split(['(', '<']).next()?.trim();
    is_identifier(name).then_some(name)
}

fn is_identifier(word: &str) -> bool {
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(is_identifier_char)
}

/// `text` with `names` as placeholders between the parentheses after
/// `name`, if `text` ends in `name(<cursor>)<tail>`.
fn with_placeholders(text: &str, name: &str, names: &[String], is_snippet: bool) -> Option<String> {
    let (head, tail) = split_empty_parentheses(text, is_snippet)?;
    // `new ArrayList<>()`, `new HashMap<String, Integer>()`.
    let before_name = without_type_arguments(head).strip_suffix(name)?;
    if before_name
        .chars()
        .next_back()
        .is_some_and(is_identifier_char)
    {
        return None;
    }
    // Tab stops before the name would clash with the numbers used here.
    if is_snippet && head.contains('$') {
        return None;
    }
    let head = if is_snippet {
        head.to_string()
    } else {
        escape(head)
    };
    let placeholders: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(index, name)| format!("${{{}:{}}}", index + 1, escape(name)))
        .collect();
    Some(format!("{head}({}){tail}", placeholders.join(", ")))
}

/// `head` without the type arguments at its end: `new ArrayList` for
/// `new ArrayList<>`. `head` itself when it ends in none.
fn without_type_arguments(head: &str) -> &str {
    if !head.ends_with('>') {
        return head;
    }
    let mut depth = 0usize;
    for (index, ch) in head.char_indices().rev() {
        match ch {
            '>' => depth += 1,
            '<' => {
                depth -= 1;
                if depth == 0 {
                    return &head[..index];
                }
            }
            _ => {}
        }
    }
    head
}

/// Plain text as snippet text that inserts it unchanged.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '$' | '}') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn method(label: &str, detail: &str, new_text: &str) -> Value {
        json!({
            "label": label,
            "kind": 2,
            "labelDetails": { "detail": detail, "description": "List<Customer>" },
            "sortText": "0",
            "textEdit": {
                "range": { "start": { "line": 3, "character": 25 }, "end": { "line": 3, "character": 33 } },
                "newText": new_text
            }
        })
    }

    fn list(items: Vec<Value>) -> Value {
        json!({ "jsonrpc": "2.0", "id": 7, "result": { "isIncomplete": true, "items": items } })
    }

    fn first_item(message: &Value) -> &Value {
        &message["result"]["items"][0]
    }

    #[test]
    fn empty_parentheses_get_the_parameter_names() {
        let mut message = list(vec![method(
            "findByFirstNameAndLastName",
            "(String firstName, String lastName)",
            "findByFirstNameAndLastName()",
        )]);
        assert!(add_to(&mut message));
        let item = first_item(&message);
        assert_eq!(
            item["textEdit"]["newText"],
            json!("findByFirstNameAndLastName(${1:firstName}, ${2:lastName})")
        );
        assert_eq!(item["insertTextFormat"], json!(SNIPPET));
        // The rest of the item stays as it was.
        assert_eq!(item["textEdit"]["range"]["end"]["character"], json!(33));
        assert_eq!(item["labelDetails"]["description"], json!("List<Customer>"));
    }

    #[test]
    fn the_cursor_between_the_parentheses_is_replaced() {
        for (new_text, expected) in [
            ("find($0)", "find(${1:id})"),
            ("find(${0})", "find(${1:id})"),
            ("find($1)$0", "find(${1:id})$0"),
            ("find($0);", "find(${1:id});"),
            ("find();$0", "find(${1:id});$0"),
        ] {
            let mut item = method("find", "(long id)", new_text);
            item["insertTextFormat"] = json!(SNIPPET);
            let mut message = list(vec![item]);
            assert!(add_to(&mut message), "{new_text}");
            assert_eq!(
                first_item(&message)["textEdit"]["newText"],
                json!(expected),
                "{new_text}"
            );
        }
    }

    #[test]
    fn plain_text_is_escaped_for_the_snippet() {
        let mut item = method("of", "(T value)", "Option$al.of()");
        item["label"] = json!("of");
        item["insertText"] = json!("Option$al.of");
        let mut message = list(vec![item]);
        assert!(add_to(&mut message));
        let item = first_item(&message);
        assert_eq!(
            item["textEdit"]["newText"],
            json!("Option\\$al.of(${1:value})")
        );
        // Not rewritten, but escaped: it is read as a snippet now.
        assert_eq!(item["insertText"], json!("Option\\$al.of"));
    }

    #[test]
    fn list_defaults_and_other_text_fields_are_used() {
        let mut message = json!({ "id": 1, "result": {
            "itemDefaults": { "insertTextFormat": SNIPPET },
            "items": [{
                "label": "register",
                "kind": 2,
                "labelDetails": { "detail": "(String name, String email)" },
                "textEditText": "register($0)"
            }, {
                "label": "save",
                "kind": 2,
                "labelDetails": { "detail": "(S entity)" },
                "insertText": "save($0)"
            }]
        } });
        assert!(add_to(&mut message));
        let items = &message["result"]["items"];
        assert_eq!(
            items[0]["textEditText"],
            json!("register(${1:name}, ${2:email})")
        );
        assert_eq!(items[1]["insertText"], json!("save(${1:entity})"));
    }

    #[test]
    fn array_results_and_resolved_items_are_rewritten() {
        let mut array =
            json!({ "id": 2, "result": [method("greet", "(Person person)", "greet()")] });
        assert!(add_to(&mut array));
        assert_eq!(
            array["result"][0]["textEdit"]["newText"],
            json!("greet(${1:person})")
        );

        let mut resolved =
            json!({ "id": 3, "result": method("greet", "(Person person)", "greet()") });
        assert!(add_to(&mut resolved));
        assert_eq!(
            resolved["result"]["textEdit"]["newText"],
            json!("greet(${1:person})")
        );
        assert_eq!(resolved["result"]["insertTextFormat"], json!(SNIPPET));
    }

    #[test]
    fn constructors_get_the_parameter_names() {
        let mut item = method("Customer", "(String name, String email)", "new Customer()");
        item["kind"] = json!(4);
        let mut message = list(vec![item]);
        assert!(add_to(&mut message));
        assert_eq!(
            first_item(&message)["textEdit"]["newText"],
            json!("new Customer(${1:name}, ${2:email})")
        );
    }

    #[test]
    fn parameter_names_are_read_from_the_detail() {
        let names = |detail: &str| parameter_names(detail);
        assert_eq!(
            names("(Map<String, List<Integer>> rows, int... counts)"),
            Some(vec!["rows".to_string(), "counts".to_string()])
        );
        assert_eq!(
            names("(@Param(\"name\") String name, final byte[] data)"),
            Some(vec!["name".to_string(), "data".to_string()])
        );
        assert_eq!(
            names("(Function<? super T, ? extends R> mapper) in Stream"),
            Some(vec!["mapper".to_string()])
        );
        assert_eq!(
            names("<E> java.util(Collection<? extends E> c)"),
            Some(vec!["c".to_string()])
        );
        assert_eq!(names("()"), None);
        assert_eq!(names(" sun.nio.cs.ext()"), None);
        assert_eq!(names("Foo (default package)"), None);
        assert_eq!(names("(String, int)"), None);
        assert_eq!(names("(int a[])"), None);
        assert_eq!(names(" (java.util)"), None);
        assert_eq!(names("(String name"), None);
        assert_eq!(names(""), None);
    }

    #[test]
    fn other_texts_are_left_alone() {
        for (label, detail, new_text) in [
            // No parameters.
            ("findAll", "()", "findAll()"),
            // Parameters without names.
            ("find", "(String, int)", "find()"),
            // The parentheses are already in the document.
            ("find", "(long id)", "find"),
            // A method reference.
            ("find", "(long id)", "Repo::find"),
            // An overriding method with its body.
            (
                "find",
                "(long id)",
                "public Customer find(long id) {\n    return null;\n}",
            ),
            // Something is already between the parentheses.
            ("find", "(long id)", "find(id)"),
            // Another method name.
            ("find", "(long id)", "findAll()"),
            ("find", "(long id)", "refind()"),
        ] {
            let mut message = list(vec![method(label, detail, new_text)]);
            let before = message.clone();
            assert!(!add_to(&mut message), "{new_text}");
            assert_eq!(message, before, "{new_text}");
        }
    }

    #[test]
    fn only_callables_and_responses_are_rewritten() {
        let mut field = method("find", "(long id)", "find()");
        field["kind"] = json!(5);
        let mut message = list(vec![field]);
        assert!(!add_to(&mut message));

        let mut request = json!({
            "id": 4,
            "method": "completionItem/resolve",
            "params": method("find", "(long id)", "find()"),
            "result": method("find", "(long id)", "find()")
        });
        let before = request.clone();
        assert!(!add_to(&mut request));
        assert_eq!(request, before);

        assert!(!add_to(&mut json!({ "id": 5, "result": null })));
        assert!(!add_to(
            &mut json!({ "id": 6, "result": { "isIncomplete": false } })
        ));
    }

    #[test]
    fn snippets_with_tab_stops_before_the_name_are_left_alone() {
        let mut item = method("find", "(long id)", "${1:repo}.find()");
        item["insertTextFormat"] = json!(SNIPPET);
        let mut message = list(vec![item]);
        assert!(!add_to(&mut message));
    }

    #[test]
    fn names_are_escaped_in_placeholders() {
        let mut message = list(vec![method("put", "(String $key, Object value)", "put()")]);
        assert!(add_to(&mut message));
        assert_eq!(
            first_item(&message)["textEdit"]["newText"],
            json!("put(${1:\\$key}, ${2:value})")
        );
    }

    #[test]
    fn constructors_after_their_package_get_the_parameter_names() {
        let mut item = method(
            "Person",
            " dev.example.demo(String name, int age)",
            "Person(${0})",
        );
        item["kind"] = json!(4);
        item["insertTextFormat"] = json!(SNIPPET);
        let mut message = list(vec![item]);
        assert!(add_to(&mut message));
        assert_eq!(
            first_item(&message)["textEdit"]["newText"],
            json!("Person(${1:name}, ${2:age})")
        );
    }

    #[test]
    fn constructors_with_type_arguments_get_the_parameter_names() {
        for (label, new_text, expected) in [
            (
                "ArrayList",
                "new ArrayList<>()",
                "new ArrayList<>(${1:initialCapacity})",
            ),
            (
                "HashMap<K, V>",
                "new HashMap<String, List<Integer>>()",
                "new HashMap<String, List<Integer>>(${1:initialCapacity})",
            ),
        ] {
            let mut item = method(label, "(int initialCapacity)", new_text);
            item["kind"] = json!(4);
            let mut message = list(vec![item]);
            assert!(add_to(&mut message), "{new_text}");
            assert_eq!(
                first_item(&message)["textEdit"]["newText"],
                json!(expected),
                "{new_text}"
            );
        }
        // Type arguments after another name.
        let mut message = list(vec![method("List", "(int size)", "new ArrayList<>()")]);
        assert!(!add_to(&mut message));
    }

    #[test]
    fn receiver_parameters_are_not_arguments() {
        assert_eq!(
            parameter_names("(Customer this, int count)"),
            Some(vec!["count".to_string()])
        );
        assert_eq!(
            parameter_names("(Outer.Inner Outer.this, int count)"),
            Some(vec!["count".to_string()])
        );
        assert_eq!(parameter_names("(Customer this)"), None);
    }

    fn remember(resolves: &PendingResolves, message: Value) {
        let raw = proxy_common::encode_lsp(&message);
        resolves.remember(&Incoming::new(raw.as_bytes()));
    }

    fn resolve(id: u64, item: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "completionItem/resolve", "params": item })
    }

    /// The item the editor got from the list, after [`add_to`].
    fn listed_item() -> Value {
        let mut message = list(vec![method("find", "(long id)", "find()")]);
        assert!(add_to(&mut message));
        first_item(&message).clone()
    }

    fn resolved(requested: &Value, result: Value) -> Value {
        let mut message = json!({ "jsonrpc": "2.0", "id": 9, "result": result });
        complete_resolved(&mut message, requested);
        add_to(&mut message);
        message["result"].take()
    }

    #[test]
    fn resolved_items_without_label_details_get_the_parameter_names() {
        let requested = listed_item();
        // The server's own text, without `labelDetails` and `kind`.
        let item = resolved(
            &requested,
            json!({
                "label": "find",
                "textEdit": { "range": requested["textEdit"]["range"].clone(), "newText": "find()" },
                "documentation": "Finds one."
            }),
        );
        assert_eq!(item["textEdit"]["newText"], json!("find(${1:id})"));
        assert_eq!(item["insertTextFormat"], json!(SNIPPET));
        assert_eq!(item["documentation"], json!("Finds one."));
    }

    #[test]
    fn resolved_items_that_echo_the_snippet_keep_its_format() {
        let requested = listed_item();
        let mut echoed = requested.clone();
        echoed.as_object_mut().unwrap().remove("insertTextFormat");
        let item = resolved(&requested, echoed);
        assert_eq!(item["textEdit"]["newText"], json!("find(${1:id})"));
        assert_eq!(item["insertTextFormat"], json!(SNIPPET));
    }

    #[test]
    fn resolved_items_without_text_keep_the_editors_text() {
        let requested = listed_item();
        let item = resolved(
            &requested,
            json!({ "label": "find", "insertTextFormat": 1, "documentation": "Finds one." }),
        );
        assert_eq!(item["textEdit"], requested["textEdit"]);
        assert_eq!(item["insertTextFormat"], json!(SNIPPET));
    }

    #[test]
    fn resolved_items_with_their_own_text_keep_their_format() {
        let requested = listed_item();
        let mut message = json!({ "id": 9, "result": {
            "label": "find",
            "insertTextFormat": 1,
            "textEdit": { "range": requested["textEdit"]["range"].clone(), "newText": "x.find(1)" }
        } });
        assert!(complete_resolved(&mut message, &requested));
        assert_eq!(message["result"]["insertTextFormat"], json!(1));
        assert_eq!(message["result"]["labelDetails"], requested["labelDetails"]);
    }

    #[test]
    fn resolve_requests_are_kept_until_answered() {
        let resolves = PendingResolves::default();
        let item = listed_item();
        remember(&resolves, resolve(1, &item));
        // Not a method.
        let mut field = item.clone();
        field["kind"] = json!(5);
        remember(&resolves, resolve(2, &field));
        // Not a resolve request.
        remember(
            &resolves,
            json!({ "id": 3, "method": "textDocument/hover" }),
        );

        let answer_frame = proxy_common::encode_lsp(&json!({ "id": 1, "result": null }));
        assert!(resolves.may_answer(answer_frame.as_bytes()));
        assert_eq!(resolves.take(&json!({ "id": 2, "result": null })), None);
        assert_eq!(
            resolves.take(&json!({ "id": 1, "method": "x", "params": {} })),
            None
        );
        assert_eq!(
            resolves.take(&json!({ "id": 1, "result": null })),
            Some(item)
        );
        assert_eq!(resolves.take(&json!({ "id": 1, "result": null })), None);
        assert!(!resolves.may_answer(answer_frame.as_bytes()));
    }

    #[test]
    fn raw_messages_are_checked_for_label_details() {
        assert!(may_concern(br#"{"result":[{"labelDetails":{}}]}"#));
        assert!(!may_concern(br#"{"result":[{"label":"x"}]}"#));
    }
}
