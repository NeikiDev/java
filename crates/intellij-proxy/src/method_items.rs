use std::collections::HashMap;

use serde_json::Value;

use crate::{documents::document_uri, incoming::Incoming};

/// LSP `CompletionItemKind`s of callables: method, function, constructor.
const CALLABLE_KINDS: [u64; 3] = [2, 3, 4];
/// LSP `CompletionItemKind.Class`.
const CLASS: u64 = 7;
/// LSP `InsertTextFormat.Snippet`.
pub const SNIPPET: u64 = 2;
/// The fields that hold the inserted text, in the order editors use them.
pub const TEXT_FIELDS: [&str; 3] = ["/textEdit/newText", "/textEditText", "/insertText"];
/// What may stand between the parentheses the server inserts in a snippet:
/// nothing or the cursor.
const SNIPPET_CURSORS: [&str; 5] = ["", "$0", "${0}", "$1", "${1}"];
/// What may follow the closing parenthesis in a snippet.
const SNIPPET_TAILS: [&str; 6] = ["", ";", "$0", ";$0", "${0}", ";${0}"];
/// What may follow the closing parenthesis in plain text.
const PLAIN_TAILS: [&str; 2] = ["", ";"];
/// Requests kept at most. The server answers every request, even a
/// cancelled one, so this only matters if it does not: then all of them are
/// dropped instead of piling up.
const MAX_PENDING: usize = 64;

pub fn is_callable(item: &Value) -> bool {
    item.get("kind")
        .and_then(Value::as_u64)
        .is_some_and(|kind| CALLABLE_KINDS.contains(&kind))
}

pub fn is_class(item: &Value) -> bool {
    item.get("kind").and_then(Value::as_u64) == Some(CLASS)
}

/// Whether the item's text may end in empty parentheses: a callable, or a
/// class the server offers in place of its overloaded constructors.
pub fn may_insert_parentheses(item: &Value) -> bool {
    is_callable(item) || is_class(item)
}

pub fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

pub fn default_format(message: &Value) -> Option<u64> {
    message
        .pointer("/result/itemDefaults/insertTextFormat")
        .and_then(Value::as_u64)
}

pub fn is_snippet(item: &Value, default_format: Option<u64>) -> bool {
    item.get("insertTextFormat")
        .and_then(Value::as_u64)
        .or(default_format)
        == Some(SNIPPET)
}

/// The head and the tail of `text`, if it ends in
/// `<head>(<cursor>)<tail>`.
pub fn split_empty_parentheses(text: &str, is_snippet: bool) -> Option<(&str, &str)> {
    let open = text.rfind('(')?;
    let (inside, tail) = text[open + 1..].split_once(')')?;
    let (cursors, tails): (&[&str], &[&str]) = if is_snippet {
        (&SNIPPET_CURSORS, &SNIPPET_TAILS)
    } else {
        (&[""], &PLAIN_TAILS)
    };
    (cursors.contains(&inside) && tails.contains(&tail)).then_some((&text[..open], tail))
}

/// The id, document and position of an editor → server completion request.
pub fn completion_request<'a>(incoming: &'a Incoming) -> Option<(&'a Value, &'a str, &'a Value)> {
    if !incoming.mentions(b"\"textDocument/completion\"") {
        return None;
    }
    let message = incoming.message()?;
    if message.get("method").and_then(Value::as_str) != Some("textDocument/completion") {
        return None;
    }
    Some((
        message.get("id")?,
        document_uri(message)?,
        message.pointer("/params/position")?,
    ))
}

pub fn resolve_request<'a>(incoming: &'a Incoming) -> Option<(&'a Value, &'a Value)> {
    if !incoming.mentions(b"\"completionItem/resolve\"") {
        return None;
    }
    let message = incoming.message()?;
    if message.get("method").and_then(Value::as_str) != Some("completionItem/resolve") {
        return None;
    }
    let item = message
        .get("params")
        .filter(|item| may_insert_parentheses(item))?;
    Some((message.get("id")?, item))
}

#[derive(Default)]
pub struct PendingRequests(HashMap<Value, Value>);

impl PendingRequests {
    pub fn insert(&mut self, id: &Value, kept: Value) {
        if self.0.len() >= MAX_PENDING {
            self.0.clear();
        }
        self.0.insert(id.clone(), kept);
    }

    pub fn remove(&mut self, id: &Value) -> Option<Value> {
        self.0.remove(id)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy_common::encode_lsp;
    use serde_json::json;

    #[test]
    fn empty_parentheses_are_split_off() {
        let split = split_empty_parentheses;
        assert_eq!(split("find()", false), Some(("find", "")));
        assert_eq!(split("new Customer();", false), Some(("new Customer", ";")));
        assert_eq!(split("find($0);$0", true), Some(("find", ";$0")));
        assert_eq!(split("a(b).find(${1})", true), Some(("a(b).find", "")));
        assert_eq!(split("find($0)", false), None);
        assert_eq!(split("find(id)", true), None);
        assert_eq!(split("find() {}", false), None);
        assert_eq!(split("find", false), None);
        assert_eq!(split("find(", false), None);
    }

    #[test]
    fn the_format_of_the_list_applies_to_items_without_one() {
        let list = json!({ "result": { "itemDefaults": { "insertTextFormat": SNIPPET } } });
        let default = default_format(&list);
        assert!(is_snippet(&json!({}), default));
        assert!(!is_snippet(&json!({ "insertTextFormat": 1 }), default));
        assert!(is_snippet(&json!({ "insertTextFormat": SNIPPET }), None));
        assert!(!is_snippet(&json!({}), None));
    }

    #[test]
    fn only_resolve_requests_for_methods_and_classes_are_read() {
        let request = |method: &str, kind: u64| {
            encode_lsp(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": method,
                "params": { "label": "find", "kind": kind, "data": "completionItem/resolve" }
            }))
        };
        let raw = request("completionItem/resolve", 2);
        let incoming = Incoming::new(raw.as_bytes());
        let (id, item) = resolve_request(&incoming).unwrap();
        assert_eq!((id, &item["label"]), (&json!(3), &json!("find")));
        let raw = request("completionItem/resolve", 7);
        assert!(resolve_request(&Incoming::new(raw.as_bytes())).is_some());

        for raw in [
            request("completionItem/resolve", 5),
            request("textDocument/hover", 2),
        ] {
            assert!(resolve_request(&Incoming::new(raw.as_bytes())).is_none());
        }
    }

    #[test]
    fn unanswered_requests_do_not_pile_up() {
        let mut pending = PendingRequests::default();
        assert!(pending.is_empty());
        for id in 0..(MAX_PENDING as u64 + 10) {
            pending.insert(&json!(id), json!({}));
        }
        assert!(pending.0.len() <= MAX_PENDING);
        let last = json!(MAX_PENDING as u64 + 9);
        assert_eq!(pending.remove(&last), Some(json!({})));
        assert_eq!(pending.remove(&last), None);
    }
}
