//! Key completion in Spring Boot `application*.properties` and
//! `application*.yml` files.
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
//!
//! In YAML the key is spread over the lines: the keys above the cursor with
//! less indentation are its parents. The proxy asks for keys under them and
//! inserts the rest of each key, dotted (`hikari.maximum-pool-size` under
//! `datasource:`), which Spring Boot reads like nested keys. The server's own
//! YAML completion is empty.
//!
//! The server filters by substring of the whole key, so text typed under a
//! parent takes two questions: for the keys that go on from it
//! (`spring.datasource.ur`), and for those that have it further in (`pool`
//! in `hikari.maximum-pool-size`), of which the ones under the parent stay.

use std::{
    collections::HashSet,
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{json, Value};

use crate::{
    documents::{document_uri, is_lifecycle_notification, offset_at, track, Documents, TypedRange},
    incoming::Incoming,
    lsp_warn,
    output::Output,
};
use proxy_common::side_channel::LspChannel;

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
    pub fn handle(&self, incoming: &Incoming) -> bool {
        let mentions_config = [b".properties".as_slice(), b".yml", b".yaml"]
            .iter()
            .any(|extension| incoming.mentions(extension));
        if !mentions_config {
            return false;
        }
        let Some(message) = incoming.message() else {
            return false;
        };
        let Some(uri) = document_uri(message).filter(|uri| is_spring_config(uri)) else {
            return false;
        };
        let method = message.get("method").and_then(Value::as_str);
        if is_lifecycle_notification(method) {
            track(&mut self.documents.lock().unwrap(), uri, message);
            return false;
        }
        method == Some("textDocument/completion") && self.complete(uri, message)
    }

    fn complete(&self, uri: &str, message: &Value) -> bool {
        let Some(id) = message.get("id").cloned() else {
            return false;
        };
        let typed = {
            let documents = self.documents.lock().unwrap();
            documents
                .get(uri)
                .and_then(|text| typed_key(uri, text, message.pointer("/params/position")?))
        };
        let Some(typed) = typed else {
            return false;
        };
        let channel = self.channel.clone();
        let workspace_uri = self.workspace_uri.clone();
        self.output
            .respond_from_worker("spring-properties", id, move || {
                let keys = keys_for(&channel, &workspace_uri, &typed.queries());
                completion_list(&keys, &typed)
            })
    }
}

/// The keys the server knows for each of `queries`, one after the other.
/// After a failed one the rest is not asked.
fn keys_for<W: Write>(
    channel: &LspChannel<W>,
    workspace_uri: &str,
    queries: &[String],
) -> Vec<Value> {
    let mut keys = Vec::new();
    for query in queries {
        let argument = json!({ "uri": workspace_uri, "contains": query, "limit": MAX_KEYS });
        let mut response = channel.send_request(
            "workspace/executeCommand".into(),
            json!({ "command": KEYS_COMMAND, "arguments": [argument] }),
            KEYS_TIMEOUT,
        );
        warn_once_if_unavailable(&response);
        if response.get("error").is_some() {
            break;
        }
        if let Some(Value::Array(found)) = response.pointer_mut("/result/keys").map(Value::take) {
            keys.extend(found);
        }
    }
    keys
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

/// `application.properties`, `application-<profile>.yml` and the
/// `bootstrap` equivalents.
fn is_spring_config(uri: &str) -> bool {
    let name = uri.rsplit('/').next().unwrap_or(uri);
    let stem = [".properties", ".yml", ".yaml"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension));
    stem.is_some_and(|stem| {
        ["application", "bootstrap"].iter().any(|base| {
            stem.strip_prefix(base)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
    })
}

fn is_yaml(uri: &str) -> bool {
    uri.ends_with(".yml") || uri.ends_with(".yaml")
}

/// The key being typed at a completion position.
#[derive(Debug, PartialEq, Eq)]
struct TypedKey {
    text: String,
    range: TypedRange,
    /// YAML: the dotted keys of the parent lines (`spring.datasource`),
    /// empty at the top level and in properties files.
    parent: String,
    /// YAML: whether `: ` follows the inserted key (nothing comes after the
    /// cursor on its line).
    adds_colon: bool,
}

impl TypedKey {
    /// What to ask the server for, which filters by substring: the whole
    /// key typed so far and, under a YAML parent, the typed text alone.
    fn queries(&self) -> Vec<String> {
        if self.parent.is_empty() {
            return vec![self.text.clone()];
        }
        let whole_key = format!("{}.{}", self.parent, self.text);
        if self.text.is_empty() {
            return vec![whole_key];
        }
        vec![whole_key, self.text.clone()]
    }

    /// The part of a full key `name` to insert, `None` for a key that is
    /// not under the parent, or that has the typed text in the parent's
    /// part only (`ur` in `datasource`). Like the server, without regard to
    /// case.
    fn insertion<'a>(&self, name: &'a str) -> Option<&'a str> {
        if self.parent.is_empty() {
            return Some(name);
        }
        let rest = name.strip_prefix(self.parent.as_str())?.strip_prefix('.')?;
        let has_text = rest
            .to_ascii_lowercase()
            .contains(&self.text.to_ascii_lowercase());
        has_text.then_some(rest)
    }
}

/// The text between the start of the line's key and the cursor; `None` in a
/// comment or after the key (in the separator or the value).
fn typed_key(uri: &str, text: &str, position: &Value) -> Option<TypedKey> {
    let cursor = offset_at(text, position)?;
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let before = &text[line_start..cursor];
    let key = before.trim_start();
    let in_key = !key.starts_with(['#', '!', '-'])
        && !key.contains(|character: char| character.is_whitespace() || "=:".contains(character));
    if !in_key {
        return None;
    }
    let mut typed = TypedKey {
        text: key.to_string(),
        range: TypedRange::ending_at(position, before, key)?,
        parent: String::new(),
        adds_colon: false,
    };
    if is_yaml(uri) {
        let indent = before.len() - key.len();
        typed.parent = yaml_parent(&text[..line_start], indent)?;
        let rest_of_line = text[cursor..].split('\n').next().unwrap_or("");
        typed.adds_colon = rest_of_line.trim().is_empty();
    }
    Some(typed)
}

/// The dotted keys of the lines above that hold a line indented by
/// `indent`: each the nearest one with less indentation. `None` where the
/// line is no key: inside a list or a multi-line value.
fn yaml_parent(above: &str, indent: usize) -> Option<String> {
    let mut path = Vec::new();
    let mut limit = indent;
    for line in above.lines().rev() {
        if limit == 0 {
            break;
        }
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("---") {
            break;
        }
        let line_indent = line.len() - trimmed.len();
        if line_indent >= limit {
            continue;
        }
        path.push(yaml_parent_key(trimmed)?);
        limit = line_indent;
    }
    path.reverse();
    Some(path.join("."))
}

/// The key of a line that opens a mapping (`datasource:`); `None` for a
/// list item or a key with a value.
fn yaml_parent_key(line: &str) -> Option<&str> {
    if line.starts_with('-') {
        return None;
    }
    let (key, value) = line.split_once(':')?;
    let value = value.trim();
    let opens_mapping = value.is_empty() || value.starts_with('#');
    opens_mapping.then(|| key.trim().trim_matches(['"', '\'']))
}

/// A `CompletionList` from the keys [`KEYS_COMMAND`] found, each offered
/// once. It is always incomplete: the server filters by the typed text, so
/// the editor must ask again as the user types.
fn completion_list(keys: &[Value], typed: &TypedKey) -> Value {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for key in keys {
        let is_new = key["name"].as_str().is_some_and(|name| seen.insert(name));
        if is_new {
            items.extend(completion_item(key, typed));
        }
    }
    json!({ "isIncomplete": true, "items": items })
}

fn completion_item(key: &Value, typed: &TypedKey) -> Option<Value> {
    let name = typed.insertion(key.get("name")?.as_str()?)?;
    let deprecation = key.get("deprecation").filter(|value| !value.is_null());
    // Keys that start with the typed text come before those that contain
    // it, and deprecated keys come last.
    let rank = u8::from(!name.starts_with(&typed.text)) + 2 * u8::from(deprecation.is_some());
    let colon = if typed.adds_colon { ": " } else { "" };
    let mut item = json!({
        "label": name,
        "kind": KIND_PROPERTY,
        "filterText": name,
        "sortText": format!("{rank}{name}"),
        "textEdit": { "range": typed.range.to_lsp(), "newText": format!("{name}{colon}") },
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

    const PROPERTIES: &str = "file:///p/application.properties";
    const YAML: &str = "file:///p/application-dev.yml";

    #[test]
    fn only_spring_config_files_are_handled() {
        for uri in [
            "file:///p/src/main/resources/application.properties",
            "file:///p/application-dev.properties",
            "file:///p/bootstrap.properties",
            "file:///p/application.yml",
            "file:///p/application-prod.yaml",
        ] {
            assert!(is_spring_config(uri), "{uri}");
        }
        for uri in [
            "file:///p/messages.properties",
            "file:///p/applications.properties",
            "file:///p/application.yaml.bak",
            "file:///p/gradle/wrapper/gradle-wrapper.properties",
        ] {
            assert!(!is_spring_config(uri), "{uri}");
        }
    }

    #[test]
    fn typed_key_is_the_text_before_the_cursor() {
        let text = "spring.datasource.url=x\n  spring.jp\n# server.p\nserver.port = 80";
        assert_eq!(
            typed_key(PROPERTIES, text, &position(1, 11)),
            Some(TypedKey {
                text: "spring.jp".into(),
                range: TypedRange {
                    line: 1,
                    start: 2,
                    end: 11
                },
                parent: String::new(),
                adds_colon: false,
            })
        );
        assert_eq!(
            typed_key(PROPERTIES, text, &position(0, 6)).map(|typed| typed.text),
            Some("spring".into())
        );
        assert_eq!(
            typed_key(PROPERTIES, "", &position(0, 0)).map(|typed| typed.text),
            Some(String::new())
        );
        // Comments, values and the separator are not key positions.
        assert_eq!(typed_key(PROPERTIES, text, &position(2, 10)), None);
        assert_eq!(typed_key(PROPERTIES, text, &position(0, 23)), None);
        assert_eq!(typed_key(PROPERTIES, text, &position(3, 12)), None);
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
            parent: String::new(),
            adds_colon: false,
        };
        let list = completion_list(
            &[
                json!({ "name": "spring.datasource.url", "type": "java.lang.String" }),
                json!({ "name": "datasource.unit", "type": "java.lang.Boolean", "defaultValue": "false",
                  "deprecation": { "level": "ERROR", "reason": "Gone.", "replacement": "datasource.units" } }),
            ],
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
            completion_list(&[], &typed),
            json!({ "isIncomplete": true, "items": [] })
        );
    }

    #[test]
    fn yaml_keys_are_completed_under_their_parents() {
        let text = "server:\n  port: 8080\nspring:\n  # the database\n  datasource:\n    ur\n    hikari:\n      max\n  jpa: \n    sh\n";
        let typed = typed_key(YAML, text, &position(5, 6)).unwrap();
        assert_eq!(typed.parent, "spring.datasource");
        assert_eq!(typed.queries(), ["spring.datasource.ur", "ur"]);
        assert!(typed.adds_colon);
        assert_eq!(
            typed_key(YAML, text, &position(7, 9)).unwrap().queries()[0],
            "spring.datasource.hikari.max"
        );
        // A parent key with a trailing space still opens a mapping.
        assert_eq!(
            typed_key(YAML, text, &position(9, 6)).unwrap().queries()[0],
            "spring.jpa.sh"
        );
        // Nothing typed yet: every key under the parent.
        let empty = "spring:\n  datasource:\n    ";
        assert_eq!(
            typed_key(YAML, empty, &position(2, 4)).unwrap().queries(),
            ["spring.datasource."]
        );
        // At the top level the whole key is typed.
        let top = typed_key(YAML, "spr", &position(0, 3)).unwrap();
        assert_eq!(top.parent, "");
        assert_eq!(top.queries(), ["spr"]);
        // A value is no key position.
        assert_eq!(typed_key(YAML, text, &position(1, 10)), None);
    }

    #[test]
    fn yaml_lists_and_multi_line_values_are_no_key_positions() {
        let list = "spring:\n  profiles:\n    group:\n      - a\n        b\n";
        assert_eq!(typed_key(YAML, list, &position(4, 9)), None);
        let block = "app:\n  text: |\n    li\n";
        assert_eq!(typed_key(YAML, block, &position(2, 6)), None);
        let item = "spring:\n  - na";
        assert_eq!(typed_key(YAML, item, &position(1, 6)), None);
        // A new document starts at the top level again.
        let documents = "spring:\n  x: 1\n---\nserv";
        assert_eq!(
            typed_key(YAML, documents, &position(3, 4))
                .unwrap()
                .queries(),
            ["serv"]
        );
    }

    #[test]
    fn yaml_items_insert_the_rest_of_the_key() {
        let typed = TypedKey {
            text: "hi".into(),
            range: TypedRange {
                line: 5,
                start: 4,
                end: 6,
            },
            parent: "spring.datasource".into(),
            adds_colon: true,
        };
        let list = completion_list(
            &[
                json!({ "name": "spring.datasource.hikari.maximum-pool-size", "type": "java.lang.Integer" }),
                json!({ "name": "spring.datasourcex.other" }),
                json!({ "name": "management.hikari" }),
            ],
            &typed,
        );
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["label"], json!("hikari.maximum-pool-size"));
        assert_eq!(
            items[0]["textEdit"]["newText"],
            json!("hikari.maximum-pool-size: ")
        );
    }

    #[test]
    fn yaml_text_inside_a_key_finds_it_under_the_parent() {
        let typed = TypedKey {
            text: "pool".into(),
            range: TypedRange {
                line: 2,
                start: 4,
                end: 8,
            },
            parent: "spring.datasource".into(),
            adds_colon: true,
        };
        assert_eq!(typed.queries(), ["spring.datasource.pool", "pool"]);
        // What the two questions find, the second one all over the project.
        let found = [
            json!({ "name": "spring.datasource.pool-name" }),
            json!({ "name": "spring.datasource.hikari.maximum-pool-size" }),
            json!({ "name": "spring.datasource.pool-name" }),
            json!({ "name": "spring.task.execution.pool.core-size" }),
            json!({ "name": "spring.datasource.Hikari.Pool-Name" }),
        ];
        let list = completion_list(&found, &typed);
        let offered: Vec<(&str, &str)> = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let label = item["label"].as_str().unwrap();
                (label, item["sortText"].as_str().unwrap())
            })
            .collect();
        // Once each, the keys that start with the text first.
        assert_eq!(
            offered,
            [
                ("pool-name", "0pool-name"),
                ("hikari.maximum-pool-size", "1hikari.maximum-pool-size"),
                ("Hikari.Pool-Name", "1Hikari.Pool-Name"),
            ]
        );
        // `ur` is in `datasource` too, which is not what was typed.
        let typed = TypedKey {
            text: "ur".into(),
            ..typed
        };
        let found = [
            json!({ "name": "spring.datasource.url" }),
            json!({ "name": "spring.datasource.name" }),
        ];
        let list = completion_list(&found, &typed);
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["label"], json!("url"));
    }
}
