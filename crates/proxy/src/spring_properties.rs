//! Key completion in Spring Boot `application*.properties` files.
//!
//! intellij-server resolves keys in these files (go to definition works) but
//! answers completion requests with an empty list. It does know every
//! configuration key of the project: `intellij.spring.boot.configKeys` lists
//! them with type and default value, filtered by a `contains` substring. The
//! proxy therefore answers key completion itself from that command.
//!
//! The command needs the text typed so far, which a completion request does
//! not carry, so the proxy mirrors the text of open Spring config files from
//! their `didOpen`/`didChange` notifications.

use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use proxy_common::{contains_subslice, parse_lsp_content};
use serde_json::{json, Value};

use crate::{
    documents::{document_uri, is_lifecycle_notification, offset_at, track, Documents, TypedRange},
    http::LspChannel,
    lsp_warn,
    output::Output,
};

const KEYS_COMMAND: &str = "intellij.spring.boot.configKeys";
/// The most keys the server returns for one query.
const MAX_KEYS: u64 = 500;
const KEYS_TIMEOUT: Duration = Duration::from_secs(5);
/// LSP `CompletionItemKind.Property`.
const KIND_PROPERTY: u8 = 10;

pub struct SpringProperties<W> {
    channel: LspChannel<W>,
    output: Output,
    workspace_uri: String,
    documents: Documents,
}

impl<W: Write + Send + 'static> SpringProperties<W> {
    pub fn new(channel: LspChannel<W>, output: Output, workspace_uri: String) -> Self {
        Self {
            channel,
            output,
            workspace_uri,
            documents: Documents::default(),
        }
    }

    /// Look at an editor message; returns whether the proxy answers it
    /// itself, so the server must not see it.
    pub fn handle(&self, raw: &[u8]) -> bool {
        if !contains_subslice(raw, b".properties") {
            return false;
        }
        let Some(message) = parse_lsp_content(raw) else {
            return false;
        };
        let Some(uri) = document_uri(&message).filter(|uri| is_spring_config(uri)) else {
            return false;
        };
        let method = message.get("method").and_then(Value::as_str);
        if is_lifecycle_notification(method) {
            track(&mut self.documents.lock().unwrap(), uri, &message);
            return false;
        }
        method == Some("textDocument/completion") && self.complete(uri, &message)
    }

    fn complete(&self, uri: &str, message: &Value) -> bool {
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let typed = {
            let documents = self.documents.lock().unwrap();
            documents
                .get(uri)
                .and_then(|text| typed_key(text, message.pointer("/params/position")?))
        };
        let Some(typed) = typed else {
            return false;
        };
        let channel = self.channel.clone();
        let argument =
            json!({ "uri": self.workspace_uri, "contains": typed.text, "limit": MAX_KEYS });
        self.output
            .respond_from_worker("spring-properties", id, move || {
                let response = channel.send_request(
                    "workspace/executeCommand".into(),
                    json!({ "command": KEYS_COMMAND, "arguments": [argument] }),
                    KEYS_TIMEOUT,
                );
                warn_once_if_unavailable(&response);
                completion_list(&response["result"], &typed)
            })
    }
}

/// [`KEYS_COMMAND`] is not a documented part of the server and may change
/// with a server update; say so in the log instead of showing an empty list
/// without a reason.
fn warn_once_if_unavailable(response: &Value) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let Some(error) = response.get("error") else {
        return;
    };
    if !WARNED.swap(true, Ordering::Relaxed) {
        lsp_warn!(
            "[spring] no key completion in properties files: the server rejected \
             `{KEYS_COMMAND}` ({error}). A server update may have changed the command."
        );
    }
}

/// `application.properties`, `application-<profile>.properties` and the
/// `bootstrap` equivalents.
fn is_spring_config(uri: &str) -> bool {
    let name = uri.rsplit('/').next().unwrap_or(uri);
    name.strip_suffix(".properties").is_some_and(|stem| {
        ["application", "bootstrap"].iter().any(|base| {
            stem.strip_prefix(base)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
    })
}

/// The key being typed at a completion position.
#[derive(Debug, PartialEq, Eq)]
struct TypedKey {
    text: String,
    range: TypedRange,
}

/// The text between the start of the line's key and the cursor; `None` in a
/// comment or after the key (in the separator or the value).
fn typed_key(text: &str, position: &Value) -> Option<TypedKey> {
    let cursor = offset_at(text, position)?;
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let before = &text[line_start..cursor];
    let key = before.trim_start();
    let in_key = !key.starts_with(['#', '!'])
        && !key.contains(|character: char| character.is_whitespace() || "=:".contains(character));
    if !in_key {
        return None;
    }
    Some(TypedKey {
        text: key.to_string(),
        range: TypedRange::ending_at(position, before, key)?,
    })
}

/// A `CompletionList` from the result of [`KEYS_COMMAND`]. It is always
/// incomplete: the server filters by the typed text, so the editor must ask
/// again as the user types.
fn completion_list(keys: &Value, typed: &TypedKey) -> Value {
    let items: Vec<Value> = keys["keys"]
        .as_array()
        .map(|keys| {
            keys.iter()
                .filter_map(|key| completion_item(key, typed))
                .collect()
        })
        .unwrap_or_default();
    json!({ "isIncomplete": true, "items": items })
}

fn completion_item(key: &Value, typed: &TypedKey) -> Option<Value> {
    let name = key.get("name")?.as_str()?;
    let deprecation = key.get("deprecation").filter(|value| !value.is_null());
    // Keys that start with the typed text come before those that contain
    // it, and deprecated keys come last.
    let rank = u8::from(!name.starts_with(&typed.text)) + 2 * u8::from(deprecation.is_some());
    let mut item = json!({
        "label": name,
        "kind": KIND_PROPERTY,
        "filterText": name,
        "sortText": format!("{rank}{name}"),
        "textEdit": { "range": typed.range.to_lsp(), "newText": name },
    });
    if let Some(type_name) = key.get("type").and_then(Value::as_str) {
        item["detail"] = json!(type_name);
    }
    if let Some(documentation) = documentation(key, deprecation) {
        item["documentation"] = json!(documentation);
    }
    if deprecation.is_some() {
        item["tags"] = json!([1]);
    }
    Some(item)
}

fn documentation(key: &Value, deprecation: Option<&Value>) -> Option<String> {
    let default = key
        .get("defaultValue")
        .and_then(Value::as_str)
        .map(|value| format!("Default: {value}"));
    let lines: Vec<String> = deprecation
        .map(deprecation_note)
        .into_iter()
        .chain(default)
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `Deprecated: <reason> Use <replacement>.` from the server's deprecation
/// object (`reason` and `replacement` are both optional).
fn deprecation_note(deprecation: &Value) -> String {
    let text = |field: &str| deprecation.get(field).and_then(Value::as_str);
    let mut note = String::from("Deprecated");
    if let Some(reason) = text("reason") {
        note.push_str(&format!(": {reason}"));
    }
    if let Some(replacement) = text("replacement") {
        note.push_str(&format!(" Use {replacement}."));
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;

    #[test]
    fn only_spring_config_files_are_handled() {
        for uri in [
            "file:///p/src/main/resources/application.properties",
            "file:///p/application-dev.properties",
            "file:///p/bootstrap.properties",
        ] {
            assert!(is_spring_config(uri), "{uri}");
        }
        for uri in [
            "file:///p/messages.properties",
            "file:///p/applications.properties",
            "file:///p/application.yml",
            "file:///p/gradle/wrapper/gradle-wrapper.properties",
        ] {
            assert!(!is_spring_config(uri), "{uri}");
        }
    }

    #[test]
    fn typed_key_is_the_text_before_the_cursor() {
        let text = "spring.datasource.url=x\n  spring.jp\n# server.p\nserver.port = 80";
        assert_eq!(
            typed_key(text, &position(1, 11)),
            Some(TypedKey {
                text: "spring.jp".into(),
                range: TypedRange {
                    line: 1,
                    start: 2,
                    end: 11
                }
            })
        );
        assert_eq!(
            typed_key(text, &position(0, 6)).map(|typed| typed.text),
            Some("spring".into())
        );
        assert_eq!(
            typed_key("", &position(0, 0)).map(|typed| typed.text),
            Some(String::new())
        );
        // Comments, values and the separator are not key positions.
        assert_eq!(typed_key(text, &position(2, 10)), None);
        assert_eq!(typed_key(text, &position(0, 23)), None);
        assert_eq!(typed_key(text, &position(3, 12)), None);
    }

    #[test]
    fn keys_become_completion_items_replacing_the_typed_text() {
        let typed = TypedKey {
            text: "datasource.u".into(),
            range: TypedRange {
                line: 4,
                start: 0,
                end: 12,
            },
        };
        let list = completion_list(
            &json!({ "total": 2, "keys": [
                { "name": "spring.datasource.url", "type": "java.lang.String" },
                { "name": "datasource.unit", "type": "java.lang.Boolean", "defaultValue": "false",
                  "deprecation": { "level": "ERROR", "reason": "Gone.", "replacement": "datasource.units" } },
            ] }),
            &typed,
        );
        assert_eq!(list["isIncomplete"], json!(true));
        let items = list["items"].as_array().unwrap();
        assert_eq!(items[0]["label"], json!("spring.datasource.url"));
        assert_eq!(items[0]["detail"], json!("java.lang.String"));
        assert_eq!(items[0]["sortText"], json!("1spring.datasource.url"));
        assert_eq!(
            items[0]["textEdit"],
            json!({
                "range": { "start": position(4, 0), "end": position(4, 12) },
                "newText": "spring.datasource.url"
            })
        );
        assert_eq!(items[1]["sortText"], json!("2datasource.unit"));
        assert_eq!(items[1]["tags"], json!([1]));
        assert_eq!(
            items[1]["documentation"],
            json!("Deprecated: Gone. Use datasource.units.\nDefault: false")
        );

        // A failed command yields an empty list, not an error.
        assert_eq!(
            completion_list(&Value::Null, &typed),
            json!({ "isIncomplete": true, "items": [] })
        );
    }
}
