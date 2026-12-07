//! The text of open documents, mirrored from the editor's `didOpen`,
//! `didChange` and `didClose` notifications.
//!
//! A completion request carries a position but not the text around it, so
//! the features that answer completion in the proxy keep their own copy.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use serde_json::Value;

pub type Documents = Arc<Mutex<HashMap<String, String>>>;

pub fn document_uri(message: &Value) -> Option<&str> {
    message.pointer("/params/textDocument/uri")?.as_str()
}

pub fn is_lifecycle_notification(method: Option<&str>) -> bool {
    matches!(
        method,
        Some("textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose")
    )
}

/// Keep the mirrored text of `uri` in step with a lifecycle notification.
pub fn track(documents: &mut HashMap<String, String>, uri: &str, message: &Value) {
    match message["method"].as_str() {
        Some("textDocument/didOpen") => {
            if let Some(text) = message
                .pointer("/params/textDocument/text")
                .and_then(Value::as_str)
            {
                documents.insert(uri.to_string(), text.to_string());
            }
        }
        Some("textDocument/didChange") => {
            let changes = message
                .pointer("/params/contentChanges")
                .and_then(Value::as_array);
            if let (Some(text), Some(changes)) = (documents.get_mut(uri), changes) {
                for change in changes {
                    apply_change(text, change);
                }
            }
        }
        _ => {
            documents.remove(uri);
        }
    }
}

/// Apply one `TextDocumentContentChangeEvent` (incremental or full).
fn apply_change(text: &mut String, change: &Value) {
    let Some(new_text) = change.get("text").and_then(Value::as_str) else {
        return;
    };
    let Some(range) = change.get("range").filter(|range| !range.is_null()) else {
        *text = new_text.to_string();
        return;
    };
    // A position past the last line means the end of the text.
    let offset = |edge: &str| {
        let position = range.get(edge);
        position
            .and_then(|position| offset_at(text, position))
            .unwrap_or(text.len())
    };
    let (start, end) = (offset("start"), offset("end"));
    if start <= end {
        text.replace_range(start..end, new_text);
    }
}

/// Byte offset of an LSP position (line and UTF-16 column), clamped to the
/// end of its line.
pub fn offset_at(text: &str, position: &Value) -> Option<usize> {
    let line = position.get("line")?.as_u64()? as usize;
    let character = position.get("character")?.as_u64()? as usize;
    let mut line_start = 0;
    for _ in 0..line {
        line_start += text[line_start..].find('\n')? + 1;
    }
    let line_text = text[line_start..].split(['\n', '\r']).next().unwrap_or("");
    let mut units = 0;
    for (index, character_in_line) in line_text.char_indices() {
        if units >= character {
            return Some(line_start + index);
        }
        units += character_in_line.len_utf16();
    }
    Some(line_start + line_text.len())
}

/// The LSP position (line and UTF-16 column) of a byte offset.
pub fn position_at(text: &str, offset: usize) -> Value {
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    serde_json::json!({
        "line": before.matches('\n').count(),
        "character": before[line_start..].encode_utf16().count(),
    })
}

/// The text edit range of a completion: the typed text on one line, in
/// UTF-16 columns.
#[derive(Debug, PartialEq, Eq)]
pub struct TypedRange {
    pub line: u64,
    pub start: u64,
    pub end: u64,
}

impl TypedRange {
    /// The range of `typed`, which ends at the cursor `position`; `before`
    /// is the text of the line up to the cursor.
    pub fn ending_at(position: &Value, before: &str, typed: &str) -> Option<Self> {
        let end = before.encode_utf16().count() as u64;
        Some(Self {
            line: position.get("line")?.as_u64()?,
            start: end - typed.encode_utf16().count() as u64,
            end,
        })
    }

    pub fn to_lsp(&self) -> Value {
        let position =
            |character: u64| serde_json::json!({ "line": self.line, "character": character });
        serde_json::json!({ "start": position(self.start), "end": position(self.end) })
    }
}

#[cfg(test)]
pub(crate) fn position(line: u64, character: u64) -> Value {
    serde_json::json!({ "line": line, "character": character })
}

/// The position right after the first `marker` in `text`.
#[cfg(test)]
pub(crate) fn position_after(text: &str, marker: &str) -> Value {
    position_at(text, text.find(marker).unwrap() + marker.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mirrored_text_follows_incremental_and_full_changes() {
        let uri = "file:///p/application.properties";
        let mut documents = HashMap::new();
        let notify = |documents: &mut HashMap<String, String>, method: &str, params: Value| {
            track(
                documents,
                uri,
                &json!({ "method": method, "params": params }),
            );
        };
        notify(
            &mut documents,
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "text": "a=1\nserver.port=8080\n" } }),
        );
        notify(
            &mut documents,
            "textDocument/didChange",
            json!({ "contentChanges": [
                { "range": { "start": position(1, 7), "end": position(1, 11) }, "text": "address" },
                { "range": { "start": position(2, 0), "end": position(2, 0) }, "text": "spring.d" },
            ] }),
        );
        assert_eq!(documents[uri], "a=1\nserver.address=8080\nspring.d");

        notify(
            &mut documents,
            "textDocument/didChange",
            json!({ "contentChanges": [{ "text": "x=y" }] }),
        );
        assert_eq!(documents[uri], "x=y");
        notify(&mut documents, "textDocument/didClose", json!({}));
        assert!(documents.is_empty());
    }

    #[test]
    fn a_change_past_the_last_line_appends() {
        let uri = "file:///p/a.txt";
        let mut documents = HashMap::from([(uri.to_string(), "one\ntwo".to_string())]);
        let change = |documents: &mut HashMap<String, String>, start: Value, end: Value| {
            let changes = json!([{ "range": { "start": start, "end": end }, "text": "!" }]);
            let params = json!({ "contentChanges": changes });
            let message = json!({ "method": "textDocument/didChange", "params": params });
            track(documents, uri, &message);
        };
        change(&mut documents, position(9, 0), position(9, 0));
        assert_eq!(documents[uri], "one\ntwo!");
        // A range that ends before it starts changes nothing.
        change(&mut documents, position(1, 2), position(0, 1));
        assert_eq!(documents[uri], "one\ntwo!");
    }

    #[test]
    fn positions_count_utf16_units_and_clamp_to_the_line() {
        let text = "k=\u{1F600}x\r\nnext";
        assert_eq!(offset_at(text, &position(0, 4)), Some(6));
        assert_eq!(offset_at(text, &position(0, 99)), Some(7));
        assert_eq!(offset_at(text, &position(1, 2)), Some(11));
        assert_eq!(offset_at(text, &position(5, 0)), None);
    }

    #[test]
    fn offsets_convert_back_to_positions() {
        let text = "k=\u{1F600}x\r\nnext";
        for target in [position(0, 0), position(0, 4), position(1, 2)] {
            let offset = offset_at(text, &target).unwrap();
            assert_eq!(position_at(text, offset), target);
        }
    }

    #[test]
    fn typed_range_ends_at_the_cursor() {
        let range = TypedRange::ending_at(&position(3, 9), "  \u{1F600}key", "key").unwrap();
        assert_eq!(
            range,
            TypedRange {
                line: 3,
                start: 4,
                end: 7
            }
        );
        assert_eq!(
            range.to_lsp(),
            json!({ "start": position(3, 4), "end": position(3, 7) })
        );
    }
}
