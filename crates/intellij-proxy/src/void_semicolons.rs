//! IntelliJ mode: a `;` after a `void` method completed at the end of a
//! statement.
//!
//! JDTLS ends the text of a completed `void` method (not a constructor) with
//! a `;`: `termin.setUhrzeitVon(${1:uhrzeitVon});`. The IntelliJ server
//! sends `setUhrzeitVon()`, so the `;` had to be typed. The proxy adds it,
//! but only where the call ends a statement, which JDTLS does not check:
//!
//! - nothing but white space, a line comment or a `}` follows the word at
//!   the cursor on its line (no `;`, `)` or `(` the document has already),
//! - no `(` before the cursor is still open: not in a condition, an
//!   argument, a lambda passed as an argument or a `for` header.
//!
//! A method that returns something never gets one, so `if (dto.isDto())`
//! stays as it is. The return type is the item's `labelDetails.description`.
//!
//! The editor also asks the server to resolve the item it shows, and the
//! server answers with its text again, without the `;`. A resolved method
//! gets it back when the text the editor asked with had it.
//!
//! Runs after [`crate::argument_placeholders`], so the `;` follows the
//! parameter names.

use std::sync::{Arc, Mutex, MutexGuard};

use proxy_common::raw_has_id;
use serde_json::Value;

use crate::{
    completions::completion_items,
    documents::{offset_at, Documents},
    incoming::Incoming,
    java_source::{code_only, hidden_regions, identifier_end, is_hidden_at, trailing_identifier},
    method_items::{
        completion_request, default_format, is_snippet, resolve_request, PendingRequests,
        TEXT_FIELDS,
    },
};

/// LSP `CompletionItemKind`s of methods: method, function. Not constructors.
const METHOD_KINDS: [u64; 2] = [2, 3];
/// The final cursor a snippet may end with, after the `)`.
const SNIPPET_ENDS: [&str; 2] = ["$0", "${0}"];

#[derive(Default)]
struct Pending {
    /// Completion request ids at the end of a statement.
    completions: PendingRequests,
    /// Resolve request id → the item the editor asked to resolve.
    resolves: PendingRequests,
}

/// The completion and resolve requests whose `void` methods get a `;`, by
/// request id, until the server answers them.
#[derive(Clone, Default)]
pub struct VoidSemicolons {
    /// The mirrored text of open Java files ([`crate::java_files`]).
    documents: Documents,
    pending: Arc<Mutex<Pending>>,
}

impl VoidSemicolons {
    pub fn new(documents: Documents) -> Self {
        Self {
            documents,
            pending: Arc::default(),
        }
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Editor → server: keep a request the server answers, if its `void`
    /// methods get a `;`. Not for requests the proxy answers itself: their
    /// entries would never be taken out again.
    pub fn remember(&self, incoming: &Incoming) {
        self.remember_completion(incoming);
        self.remember_resolve(incoming);
    }

    fn remember_completion(&self, incoming: &Incoming) {
        let Some((id, uri, position)) = completion_request(incoming) else {
            return;
        };
        if let Some(text) = self.documents.lock().unwrap().get(uri) {
            self.completion_requested(id, text, position);
        }
    }

    /// Editor → server: a completion request at `position` in `text`. Kept
    /// when the word at the cursor ends a statement.
    pub fn completion_requested(&self, id: &Value, text: &str, position: &Value) {
        if ends_statement(text, position) {
            self.pending().completions.insert(id, Value::Null);
        }
    }

    /// Editor → server: keep a resolve request for a `void` method whose
    /// text ends with a `;`.
    fn remember_resolve(&self, incoming: &Incoming) {
        let Some((id, item)) = resolve_request(incoming) else {
            return;
        };
        if is_void_method(item) && has_semicolon(item) {
            self.pending().resolves.insert(id, item.clone());
        }
    }

    /// Whether a raw server message may answer a kept request. Checked
    /// before parsing.
    pub fn may_answer(&self, raw: &[u8]) -> bool {
        if !raw_has_id(raw) {
            return false;
        }
        let pending = self.pending();
        !pending.completions.is_empty() || !pending.resolves.is_empty()
    }

    /// Server → editor: end the text of the `void` methods in the answer to
    /// a kept request with a `;`. Returns whether anything changed.
    pub fn add_to(&self, message: &mut Value) -> bool {
        if message.get("method").is_some() {
            return false;
        }
        let Some(id) = message.get("id") else {
            return false;
        };
        let (at_statement_end, requested) = {
            let mut pending = self.pending();
            (
                pending.completions.remove(id).is_some(),
                pending.resolves.remove(id),
            )
        };
        if at_statement_end {
            return add_to_list(message);
        }
        match (requested, message.get_mut("result")) {
            (Some(requested), Some(result)) => add_to_resolved(result, &requested),
            _ => false,
        }
    }
}

/// Whether the word at `position` in `text` ends a statement: nothing but
/// white space, a line comment or a `}` follows it on its line, and it
/// stands in no open `(` or `[`.
fn ends_statement(text: &str, position: &Value) -> bool {
    let Some(cursor) = offset_at(text, position) else {
        return false;
    };
    let rest = &text[identifier_end(text, cursor)..];
    if !ends_line(rest.lines().next().unwrap_or_default()) {
        return false;
    }
    let before = &text[..cursor];
    let word_start = cursor - trailing_identifier(before).len();
    let hidden = hidden_regions(before);
    !is_hidden_at(&hidden, cursor) && starts_in_block(&code_only(&before[..word_start], &hidden))
}

fn ends_line(rest_of_line: &str) -> bool {
    let rest = rest_of_line.trim_start();
    rest.is_empty() || rest.starts_with("//") || rest.starts_with('}')
}

/// Whether the end of `code` stands directly in a block: the first bracket
/// before it that is not closed again is a `{`, not a `(` or `[`.
fn starts_in_block(code: &str) -> bool {
    let mut depth = 0usize;
    for character in code.chars().rev() {
        match character {
            ')' | ']' | '}' => depth += 1,
            '{' if depth == 0 => return true,
            '(' | '[' if depth == 0 => return false,
            '(' | '[' | '{' => depth -= 1,
            _ => {}
        }
    }
    false
}

fn is_void_method(item: &Value) -> bool {
    let is_method = item
        .get("kind")
        .and_then(Value::as_u64)
        .is_some_and(|kind| METHOD_KINDS.contains(&kind));
    let return_type = item
        .pointer("/labelDetails/description")
        .and_then(Value::as_str);
    is_method && return_type.is_some_and(|return_type| return_type.trim() == "void")
}

fn has_semicolon(item: &Value) -> bool {
    TEXT_FIELDS.iter().any(|pointer| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .is_some_and(|text| {
                let text = SNIPPET_ENDS
                    .iter()
                    .find_map(|end| text.strip_suffix(end))
                    .unwrap_or(text);
                text.ends_with(");")
            })
    })
}

fn add_to_list(message: &mut Value) -> bool {
    let default_format = default_format(message);
    let Some(items) = completion_items(message) else {
        return false;
    };
    let mut changed = false;
    for item in items {
        if is_void_method(item) {
            let is_snippet = is_snippet(item, default_format);
            changed |= add_to_text(item, is_snippet);
        }
    }
    changed
}

/// A resolved method: the `;` of the item the editor asked with, where the
/// server sends the text back without it.
fn add_to_resolved(result: &mut Value, requested: &Value) -> bool {
    if !result.is_object() {
        return false;
    }
    let requested_format = requested.get("insertTextFormat").and_then(Value::as_u64);
    let is_snippet = is_snippet(result, requested_format);
    add_to_text(result, is_snippet)
}

fn add_to_text(item: &mut Value, is_snippet: bool) -> bool {
    let mut changed = false;
    for pointer in TEXT_FIELDS {
        let Some(field) = item.pointer_mut(pointer) else {
            continue;
        };
        if let Some(text) = field
            .as_str()
            .and_then(|text| with_semicolon(text, is_snippet))
        {
            *field = Value::String(text);
            changed = true;
        }
    }
    changed
}

/// `text` with a `;` after its closing parenthesis, if it ends in one (in a
/// snippet, maybe followed by the final cursor).
fn with_semicolon(text: &str, is_snippet: bool) -> Option<String> {
    if text.ends_with(')') {
        return Some(format!("{text};"));
    }
    if !is_snippet {
        return None;
    }
    SNIPPET_ENDS.iter().find_map(|end| {
        let head = text.strip_suffix(end)?;
        head.ends_with(')').then(|| format!("{head};{end}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn method(new_text: &str, return_type: &str) -> Value {
        json!({
            "label": "setUhrzeitVon",
            "kind": 2,
            "labelDetails": { "detail": "(LocalTime uhrzeitVon)", "description": return_type },
            "insertTextFormat": 2,
            "textEdit": {
                "range": { "start": { "line": 0, "character": 7 }, "end": { "line": 0, "character": 13 } },
                "newText": new_text
            }
        })
    }

    fn position(cursor: u64) -> Value {
        json!({ "line": 0, "character": cursor })
    }

    /// Whether a completion at the `|` in `line` gets a `;`.
    fn ends_statement_at(line: &str) -> bool {
        let cursor = line.find('|').unwrap();
        let text = line.replace('|', "");
        ends_statement(&text, &crate::documents::position_at(&text, cursor))
    }

    #[test]
    fn statements_end_after_the_word() {
        for code in [
            "void a() {\n  termin.setUhr|\n}",
            "void a() { termin.setUhr| }",
            "void a() { termin.setUhr|  // Beginn\n}",
            "void a() { if (b) termin.setUhr|\n}",
            "void a() { for (int i = 0; i < n; i++) termin.setUhr|\n}",
            "void a() { list.forEach(t -> { t.setUhr|\n}",
            "void a() { switch (b) { case A -> run|\n}",
            "void a() { foo(\"(\"); termin.setUhr|\n}",
            "void a() { foo(new int[] { 1 }); termin.setUhr|\n}",
            "void a() { termin.|\n}",
        ] {
            assert!(ends_statement_at(code), "{code}");
        }
    }

    #[test]
    fn calls_inside_parentheses_or_before_code_do_not_end_a_statement() {
        for code in [
            "void a() { if (dto.isD|\n}",
            "void a() { if (dto.isD|) {}\n}",
            "void a() { list.forEach(t -> t.setUhr|\n}",
            "void a() { for (int i = 0; i < n; it.adv|\n}",
            "void a() { foo(new int[] { 1 }, t.setUhr|\n}",
            "void a() { termin.setUhr|;\n}",
            "void a() { termin.setUhr|(x);\n}",
            "void a() { termin.setUhr| + 1;\n}",
            "void a() { // termin.setUhr|\n}",
            "void a() { String s = \"termin.setUhr|\n}",
            "termin.setUhr|",
        ] {
            assert!(!ends_statement_at(code), "{code}");
        }
    }

    fn answer(items: Vec<Value>) -> Value {
        let semicolons = VoidSemicolons::default();
        semicolons.completion_requested(&json!(7), "void a() { termin.setUhr\n}", &position(24));
        let mut message = json!({ "jsonrpc": "2.0", "id": 7, "result": { "isIncomplete": false, "items": items } });
        semicolons.add_to(&mut message);
        message
    }

    fn new_text(message: &Value, index: usize) -> &Value {
        &message["result"]["items"][index]["textEdit"]["newText"]
    }

    #[test]
    fn void_methods_get_a_semicolon() {
        let message = answer(vec![
            method("setUhrzeitVon(${1:uhrzeitVon})", "void"),
            method("clear()", "void"),
            method("run()$0", "void"),
            method("run(${0})", "void"),
        ]);
        assert_eq!(
            new_text(&message, 0),
            &json!("setUhrzeitVon(${1:uhrzeitVon});")
        );
        assert_eq!(new_text(&message, 1), &json!("clear();"));
        assert_eq!(new_text(&message, 2), &json!("run();$0"));
        assert_eq!(new_text(&message, 3), &json!("run(${0});"));
    }

    #[test]
    fn other_items_are_left_alone() {
        let mut constructor = method("Termin()", "void");
        constructor["kind"] = json!(4);
        let mut plain = method("run()$0", "void");
        plain["insertTextFormat"] = json!(1);
        let items = vec![
            method("isDto()", "boolean"),
            method("getUhrzeitVon()", "LocalTime"),
            method("setUhrzeitVon();", "void"),
            method("setUhrzeitVon", "void"),
            method("@Override\npublic void run() {\n}", "void"),
            constructor,
            plain,
        ];
        let message = answer(items.clone());
        assert_eq!(message["result"]["items"], json!(items));
    }

    #[test]
    fn completions_that_do_not_end_a_statement_are_left_alone() {
        let semicolons = VoidSemicolons::default();
        // `if (termin.setUhr|`
        semicolons.completion_requested(&json!(7), "if (termin.setUhr\n", &position(17));
        let mut message =
            json!({ "jsonrpc": "2.0", "id": 7, "result": [method("clear()", "void")] });
        assert!(!semicolons.add_to(&mut message));
        assert!(!semicolons.may_answer(&frame(&message)));
    }

    fn frame(message: &Value) -> Vec<u8> {
        proxy_common::encode_lsp(message).into_bytes()
    }

    fn resolve_request(item: &Value) -> Vec<u8> {
        frame(&json!({
            "jsonrpc": "2.0", "id": 12, "method": "completionItem/resolve", "params": item
        }))
    }

    const URI: &str = "file:///p/A.java";

    fn completion_request(cursor: u64) -> Vec<u8> {
        frame(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "textDocument/completion",
            "params": { "textDocument": { "uri": URI }, "position": position(cursor) }
        }))
    }

    #[test]
    fn completion_requests_are_checked_against_the_open_file() {
        let documents = Documents::default();
        documents.lock().unwrap().insert(
            URI.to_string(),
            "void a() { if (b) {} termin.setUhr\n}".to_string(),
        );
        let semicolons = VoidSemicolons::new(documents);
        let answer = frame(&json!({ "jsonrpc": "2.0", "id": 7, "result": [] }));

        // Inside `if (b)`.
        semicolons.remember(&Incoming::new(&completion_request(16)));
        assert!(!semicolons.may_answer(&answer));

        semicolons.remember(&Incoming::new(&completion_request(34)));
        assert!(semicolons.may_answer(&answer));
        let mut message =
            json!({ "jsonrpc": "2.0", "id": 7, "result": [method("clear()", "void")] });
        assert!(semicolons.add_to(&mut message));
        assert_eq!(
            message["result"][0]["textEdit"]["newText"],
            json!("clear();")
        );
        assert!(!semicolons.may_answer(&answer));
    }

    #[test]
    fn resolved_methods_keep_their_semicolon() {
        let semicolons = VoidSemicolons::default();
        let listed = method("setUhrzeitVon(${1:uhrzeitVon});", "void");
        semicolons.remember(&Incoming::new(&resolve_request(&listed)));
        // The answer lacks `labelDetails`, `kind` and `insertTextFormat`.
        let mut answer = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "result": {
                "label": "setUhrzeitVon",
                "documentation": "Sets the start.",
                "textEdit": { "range": listed["textEdit"]["range"].clone(), "newText": "setUhrzeitVon()" }
            }
        });
        assert!(semicolons.add_to(&mut answer));
        assert_eq!(
            answer["result"]["textEdit"]["newText"],
            json!("setUhrzeitVon();")
        );
        assert!(!semicolons.add_to(&mut answer));
    }

    #[test]
    fn resolve_requests_without_a_semicolon_are_not_kept() {
        let semicolons = VoidSemicolons::default();
        let answer = frame(&json!({ "jsonrpc": "2.0", "id": 12, "result": {} }));
        for listed in [
            method("setUhrzeitVon(${1:uhrzeitVon})", "void"),
            method("isDto();", "boolean"),
        ] {
            semicolons.remember(&Incoming::new(&resolve_request(&listed)));
            assert!(!semicolons.may_answer(&answer));
        }
        semicolons.remember(&Incoming::new(&resolve_request(&method(
            "run();$0", "void",
        ))));
        assert!(semicolons.may_answer(&answer));
    }
}
