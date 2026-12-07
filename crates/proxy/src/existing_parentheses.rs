//! IntelliJ mode: no second pair of parentheses when a method is completed
//! in front of the parentheses it already has.
//!
//! Renaming the call `getVorname()` to `getName` and picking `getName()`
//! from the completion list gave `getName()()`: the IntelliJ server sends
//! the method with empty parentheses wherever the cursor is, and the editor
//! replaces only the word, so the parentheses in the document stay. JDTLS
//! leaves the parentheses out when a `(` follows the word (`omitParanthesis`
//! in Eclipse's `CompletionEngine`). The proxy does the same: when it sees a
//! `(` right after the word at the cursor, it takes the empty parentheses
//! off the text of methods and constructors (`getName()`, `getName($0);`
//! become `getName`). Text with something between its parentheses, such as
//! arguments the server filled in, is left alone.
//!
//! The editor also asks the server to resolve the item it shows, and the
//! server answers with its text again. A resolved method keeps the text the
//! editor asked with when that text has no parentheses.
//!
//! Runs before [`crate::argument_placeholders`], which then finds no empty
//! parentheses to fill.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use proxy_common::{contains_subslice, parse_lsp_content, raw_has_id};
use serde_json::Value;

use crate::documents::{offset_at, position_at};

/// LSP `CompletionItemKind`s of callables: method, function, constructor.
const CALLABLE_KINDS: [u64; 3] = [2, 3, 4];
/// LSP `InsertTextFormat.Snippet`.
const SNIPPET: u64 = 2;
/// The fields that hold the inserted text.
const TEXT_FIELDS: [&str; 3] = ["/textEdit/newText", "/textEditText", "/insertText"];
/// The ends of a completion item's ranges.
const RANGE_ENDS: [&str; 3] = [
    "/textEdit/range/end",
    "/textEdit/insert/end",
    "/textEdit/replace/end",
];
/// What may stand between the parentheses the server inserts in a snippet.
const SNIPPET_CURSORS: [&str; 5] = ["", "$0", "${0}", "$1", "${1}"];
/// What may follow the closing parenthesis in a snippet.
const SNIPPET_TAILS: [&str; 6] = ["", ";", "$0", ";$0", "${0}", ";${0}"];
/// What may follow the closing parenthesis in plain text.
const PLAIN_TAILS: [&str; 2] = ["", ";"];
/// Requests kept at most, each kind. The server answers every request, so
/// this only matters if it does not: then the oldest are dropped.
const MAX_PENDING: usize = 64;

#[derive(Default)]
struct Pending {
    /// Completion request id → position of the `(` after the cursor's word.
    completions: HashMap<Value, Value>,
    /// Resolve request id → the item the editor asked to resolve.
    resolves: HashMap<Value, Value>,
}

/// The completion and resolve requests whose answers lose their
/// parentheses, by request id, until the server answers them.
#[derive(Clone, Default)]
pub struct ExistingParentheses(Arc<Mutex<Pending>>);

impl ExistingParentheses {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Editor → server: a completion request at `position` in `text`. Kept
    /// when a `(` follows the word at the cursor.
    pub fn completion_requested(&self, id: &Value, text: &str, position: &Value) {
        let Some(open) = parenthesis_after_word(text, position) else {
            return;
        };
        let mut pending = self.pending();
        if pending.completions.len() >= MAX_PENDING {
            pending.completions.clear();
        }
        pending.completions.insert(id.clone(), open);
    }

    /// Editor → server: keep a resolve request for a method whose text has
    /// no parentheses.
    pub fn remember_resolve(&self, raw: &[u8]) {
        if !contains_subslice(raw, b"\"completionItem/resolve\"") {
            return;
        }
        let Some(mut message) = parse_lsp_content(raw) else {
            return;
        };
        if message.get("method").and_then(Value::as_str) != Some("completionItem/resolve") {
            return;
        }
        let (Some(id), Some(item)) = (message.get("id").cloned(), message.get_mut("params")) else {
            return;
        };
        if !is_callable(item) || !has_bare_name(item) {
            return;
        }
        let item = item.take();
        let mut pending = self.pending();
        if pending.resolves.len() >= MAX_PENDING {
            pending.resolves.clear();
        }
        pending.resolves.insert(id, item);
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

    /// Server → editor: take the empty parentheses off the methods in the
    /// answer to a kept request. Returns whether anything changed.
    pub fn remove_from(&self, message: &mut Value) -> bool {
        if message.get("method").is_some() {
            return false;
        }
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let (open, requested) = {
            let mut pending = self.pending();
            (
                pending.completions.remove(&id),
                pending.resolves.remove(&id),
            )
        };
        let Some(result) = message.get_mut("result") else {
            return false;
        };
        if let Some(open) = open {
            return remove_from_list(result, &open);
        }
        match requested {
            Some(requested) => keep_requested_text(result, &requested),
            None => false,
        }
    }
}

/// The position of the `(` right after the word at `position` (the cursor
/// may be inside the word or at its end), if there is one.
fn parenthesis_after_word(text: &str, position: &Value) -> Option<Value> {
    let cursor = offset_at(text, position)?;
    let word_end = text[cursor..]
        .char_indices()
        .find(|&(_, ch)| !is_identifier_char(ch))
        .map_or(text.len(), |(index, _)| cursor + index);
    text[word_end..]
        .starts_with('(')
        .then(|| position_at(text, word_end))
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn remove_from_list(result: &mut Value, open: &Value) -> bool {
    let default_format = result
        .pointer("/itemDefaults/insertTextFormat")
        .and_then(Value::as_u64);
    let items = match result {
        Value::Array(items) => items,
        result => match result.get_mut("items").and_then(Value::as_array_mut) {
            Some(items) => items,
            None => return false,
        },
    };
    let mut changed = false;
    for item in items {
        changed |= remove_from_item(item, default_format, open);
    }
    changed
}

fn remove_from_item(item: &mut Value, default_format: Option<u64>, open: &Value) -> bool {
    if !is_callable(item) {
        return false;
    }
    let is_snippet = item
        .get("insertTextFormat")
        .and_then(Value::as_u64)
        .or(default_format)
        == Some(SNIPPET);
    let mut changed = false;
    for pointer in TEXT_FIELDS {
        let Some(field) = item.pointer_mut(pointer) else {
            continue;
        };
        if let Some(head) = field
            .as_str()
            .and_then(|text| without_empty_parentheses(text, is_snippet))
        {
            *field = Value::String(head.to_string());
            changed = true;
        }
    }
    if changed {
        // A range that reaches over the `(` would replace the parentheses
        // that are kept.
        for pointer in RANGE_ENDS {
            if let Some(end) = item.pointer_mut(pointer) {
                if is_after(end, open) {
                    *end = open.clone();
                }
            }
        }
    }
    changed
}

/// A resolved method: the text of the item the editor asked with, where the
/// server sends the parentheses back.
fn keep_requested_text(result: &mut Value, requested: &Value) -> bool {
    if !result.is_object() {
        return false;
    }
    let is_snippet = result
        .get("insertTextFormat")
        .or_else(|| requested.get("insertTextFormat"))
        .and_then(Value::as_u64)
        == Some(SNIPPET);
    let mut changed = false;
    for pointer in TEXT_FIELDS {
        let Some(text) = result.pointer(pointer).and_then(Value::as_str) else {
            continue;
        };
        let Some(wanted) = requested.pointer(pointer).and_then(Value::as_str) else {
            continue;
        };
        if without_empty_parentheses(text, is_snippet) != Some(wanted) {
            continue;
        }
        let wanted = Value::String(wanted.to_string());
        if let Some(field) = result.pointer_mut(pointer) {
            *field = wanted;
        }
        changed = true;
    }
    if changed && result.get("textEdit").is_some() {
        if let Some(edit) = requested.get("textEdit") {
            // The ranges the editor had, which stop at the `(`.
            for key in ["range", "insert", "replace"] {
                if let (Some(range), Some(field)) = (edit.get(key), result["textEdit"].get_mut(key))
                {
                    *field = range.clone();
                }
            }
        }
    }
    changed
}

/// `text` up to its empty parentheses, if it ends in
/// `<name>(<cursor>)<tail>`.
fn without_empty_parentheses(text: &str, is_snippet: bool) -> Option<&str> {
    let open = text.rfind('(')?;
    let head = &text[..open];
    let (inside, tail) = text[open + 1..].split_once(')')?;
    let (cursors, tails): (&[&str], &[&str]) = if is_snippet {
        (&SNIPPET_CURSORS, &SNIPPET_TAILS)
    } else {
        (&[""], &PLAIN_TAILS)
    };
    let ends_in_name = head
        .chars()
        .last()
        .is_some_and(|last| is_identifier_char(last) || last == '>');
    (ends_in_name && cursors.contains(&inside) && tails.contains(&tail)).then_some(head)
}

/// Whether the item's text is a name without parentheses (`getName`,
/// `ArrayList<>`).
fn has_bare_name(item: &Value) -> bool {
    TEXT_FIELDS.iter().any(|pointer| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .is_some_and(|text| {
                !text.is_empty()
                    && text
                        .chars()
                        .all(|ch| is_identifier_char(ch) || ch == '<' || ch == '>')
            })
    })
}

fn is_callable(item: &Value) -> bool {
    item.get("kind")
        .and_then(Value::as_u64)
        .is_some_and(|kind| CALLABLE_KINDS.contains(&kind))
}

/// Whether LSP position `a` comes after `b`.
fn is_after(a: &Value, b: &Value) -> bool {
    let key = |position: &Value| {
        (
            position.get("line").and_then(Value::as_u64),
            position.get("character").and_then(Value::as_u64),
        )
    };
    key(a) > key(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn range(start: u64, end: u64) -> Value {
        json!({ "start": { "line": 0, "character": start }, "end": { "line": 0, "character": end } })
    }

    fn method(new_text: &str) -> Value {
        json!({
            "label": "getVorname",
            "kind": 2,
            "labelDetails": { "detail": "()" },
            "textEdit": { "range": range(4, 11), "newText": new_text }
        })
    }

    /// A completion request at `cursor` in `text`, then the answer `items`.
    fn answer(text: &str, cursor: u64, items: Vec<Value>) -> Value {
        let parentheses = ExistingParentheses::default();
        parentheses.completion_requested(
            &json!(7),
            text,
            &json!({ "line": 0, "character": cursor }),
        );
        let mut message = json!({ "jsonrpc": "2.0", "id": 7, "result": { "isIncomplete": false, "items": items } });
        parentheses.remove_from(&mut message);
        message
    }

    #[test]
    fn finds_the_parenthesis_after_the_word() {
        let at = |text: &str, cursor: u64| {
            parenthesis_after_word(text, &json!({ "line": 0, "character": cursor }))
        };
        // `dto.getVorn|();`
        assert_eq!(
            at("dto.getVorn();", 11),
            Some(json!({ "line": 0, "character": 11 }))
        );
        // `dto.get|Vorname()`: the cursor inside the word.
        assert_eq!(
            at("dto.getVorname()", 7),
            Some(json!({ "line": 0, "character": 14 }))
        );
        assert_eq!(at("dto.getVorn;", 11), None);
        assert_eq!(at("dto.getVorn", 11), None);
        assert_eq!(at("dto.getVorn ()", 11), None);
    }

    #[test]
    fn leaves_out_the_parentheses_when_the_document_has_them() {
        for new_text in [
            "getVorname()",
            "getVorname($0)",
            "getVorname();",
            "getVorname()$0",
        ] {
            let mut item = method(new_text);
            item["insertTextFormat"] = json!(2);
            let message = answer("dto.getVorn();", 11, vec![item]);
            assert_eq!(
                message["result"]["items"][0]["textEdit"]["newText"],
                json!("getVorname"),
                "{new_text}"
            );
        }
    }

    #[test]
    fn snippet_cursors_are_only_read_in_snippets() {
        let mut item = method("getVorname($0)");
        item["insertTextFormat"] = json!(1);
        let message = answer("dto.getVorn();", 11, vec![item]);
        assert_eq!(
            message["result"]["items"][0]["textEdit"]["newText"],
            json!("getVorname($0)")
        );
        let mut item = method("getVorname($0)");
        item["insertTextFormat"] = json!(2);
        let message = answer("dto.getVorn();", 11, vec![item]);
        assert_eq!(
            message["result"]["items"][0]["textEdit"]["newText"],
            json!("getVorname")
        );
    }

    #[test]
    fn keeps_the_parentheses_without_a_parenthesis_in_the_document() {
        let message = answer("dto.getVorn;", 11, vec![method("getVorname()")]);
        assert_eq!(
            message["result"]["items"][0]["textEdit"]["newText"],
            json!("getVorname()")
        );
    }

    #[test]
    fn leaves_fields_and_filled_arguments_alone() {
        let mut field = method("vorname()");
        field["kind"] = json!(5);
        let message = answer(
            "dto.getVorn();",
            11,
            vec![field, method("find(id)"), method("Repo::find")],
        );
        let items = &message["result"]["items"];
        assert_eq!(items[0]["textEdit"]["newText"], json!("vorname()"));
        assert_eq!(items[1]["textEdit"]["newText"], json!("find(id)"));
        assert_eq!(items[2]["textEdit"]["newText"], json!("Repo::find"));
    }

    #[test]
    fn constructors_lose_their_parentheses_too() {
        let mut item = method("Kunde()");
        item["kind"] = json!(4);
        let mut diamond = method("ArrayList<>()");
        diamond["kind"] = json!(4);
        let message = answer("new Kun()", 7, vec![item, diamond]);
        let items = &message["result"]["items"];
        assert_eq!(items[0]["textEdit"]["newText"], json!("Kunde"));
        assert_eq!(items[1]["textEdit"]["newText"], json!("ArrayList<>"));
    }

    #[test]
    fn ranges_stop_at_the_parenthesis() {
        let item = json!({
            "label": "getName",
            "kind": 2,
            "insertTextFormat": 2,
            "textEdit": {
                "insert": range(4, 11),
                "replace": range(4, 13),
                "newText": "getName($0)"
            }
        });
        let message = answer("dto.getName()", 11, vec![item]);
        let edit = &message["result"]["items"][0]["textEdit"];
        assert_eq!(edit["newText"], json!("getName"));
        assert_eq!(edit["insert"], range(4, 11));
        assert_eq!(edit["replace"], range(4, 11));
    }

    #[test]
    fn other_requests_are_left_alone() {
        let parentheses = ExistingParentheses::default();
        parentheses.completion_requested(
            &json!(7),
            "dto.getVorn();",
            &json!({ "line": 0, "character": 11 }),
        );
        let mut message = json!({ "jsonrpc": "2.0", "id": 8, "result": [method("getVorname()")] });
        assert!(!parentheses.remove_from(&mut message));
        // Answered once: the same id later is someone else's.
        let mut first = json!({ "jsonrpc": "2.0", "id": 7, "result": [method("getVorname()")] });
        assert!(parentheses.remove_from(&mut first));
        let mut again = json!({ "jsonrpc": "2.0", "id": 7, "result": [method("getVorname()")] });
        assert!(!parentheses.remove_from(&mut again));
    }

    fn resolve_request(item: &Value) -> Vec<u8> {
        proxy_common::encode_lsp(&json!({
            "jsonrpc": "2.0", "id": 12, "method": "completionItem/resolve", "params": item
        }))
        .into_bytes()
    }

    #[test]
    fn resolved_methods_keep_the_text_without_parentheses() {
        let parentheses = ExistingParentheses::default();
        let listed = method("getVorname");
        parentheses.remember_resolve(&resolve_request(&listed));
        assert!(parentheses.may_answer(&resolve_request(&json!({}))));
        let mut message = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "result": {
                "label": "getVorname",
                "documentation": "Der Vorname.",
                "textEdit": { "range": range(4, 13), "newText": "getVorname()" }
            }
        });
        assert!(parentheses.remove_from(&mut message));
        assert_eq!(
            message["result"]["textEdit"]["newText"],
            json!("getVorname")
        );
        assert_eq!(message["result"]["textEdit"]["range"], range(4, 11));
        assert_eq!(message["result"]["documentation"], json!("Der Vorname."));
    }

    #[test]
    fn resolved_methods_with_parentheses_are_not_kept() {
        let parentheses = ExistingParentheses::default();
        parentheses.remember_resolve(&resolve_request(&method("getVorname()")));
        assert!(!parentheses.may_answer(&resolve_request(&json!({}))));
    }
}
