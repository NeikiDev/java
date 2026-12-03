//! IntelliJ mode: `TODO` comments as diagnostics.
//!
//! JDTLS reports the task tags of a Java file (`TODO`, `FIXME`, `XXX`) as
//! information diagnostics, so they show up in Zed's diagnostics panel and
//! scrollbar. The IntelliJ server does not. The proxy adds them to the
//! server's diagnostics of each open Java file, in both ways the server may
//! send them:
//!
//! - **Pull** (`textDocument/diagnostic`): the tags are found when the editor
//!   asks, in the text the editor asks about, and added to the server's
//!   answer. An `unchanged` answer is replaced by a full one when only the
//!   tags changed.
//! - **Push** (`textDocument/publishDiagnostics`): the tags are added when
//!   the version the server reports on is the one the proxy mirrors.
//!
//! The cost stays low: nothing happens while typing. A file is scanned at
//! most once per version, the first time its diagnostics are needed, in one
//! pass over its bytes that only looks for tags inside comments.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use proxy_common::{contains_subslice, raw_has_id};
use serde_json::{json, Value};

use crate::documents::Documents;

/// What Zed shows next to the message.
const SOURCE: &str = "todo";
/// LSP `DiagnosticSeverity.Information`, as JDTLS uses for task tags.
const INFORMATION: u8 = 3;
/// At most this many tags are reported per file.
const MAX_PER_FILE: usize = 1000;
/// Pull requests whose answer has not come yet. An answer that never comes
/// (the server dropped the request) must not keep its entry forever.
const MAX_PENDING: usize = 256;

/// The comment tags to look for.
#[derive(Debug)]
pub struct Tags {
    tags: Vec<Vec<u8>>,
    /// Whether some tag starts with this byte.
    first_bytes: [bool; 256],
}

impl Tags {
    pub fn new(tags: &[String]) -> Self {
        let mut first_bytes = [false; 256];
        let tags: Vec<Vec<u8>> = tags
            .iter()
            .filter(|tag| !tag.is_empty())
            .map(|tag| tag.as_bytes().to_vec())
            .collect();
        for tag in &tags {
            first_bytes[tag[0] as usize] = true;
        }
        Self { tags, first_bytes }
    }

    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }

    /// The length of the tag that starts at `at` in `line`, as a whole
    /// word, if one does. The longest wins (`TODO` and `TODO!`).
    fn at(&self, line: &[u8], at: usize) -> Option<usize> {
        if !self.first_bytes[line[at] as usize] {
            return None;
        }
        self.tags
            .iter()
            .filter(|tag| line[at..].starts_with(tag))
            .filter(|tag| {
                let starts_word = !is_word_byte(tag[0]) || at == 0 || !is_word_byte(line[at - 1]);
                let end = at + tag.len();
                let ends_word = !is_word_byte(tag[tag.len() - 1])
                    || end == line.len()
                    || !is_word_byte(line[end]);
                starts_word && ends_word
            })
            .map(Vec::len)
            .max()
    }
}

/// Part of a Java identifier. Bytes of non-ASCII characters count too, so
/// `ÄTODO` is one word.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

/// A tag found in a comment: the byte range from the tag to the end of its
/// text on that line.
#[derive(Debug, PartialEq, Eq)]
pub struct Todo {
    pub start: usize,
    pub end: usize,
}

/// The tags in the comments of the Java source `text`, in order. Code,
/// string and character literals and text blocks are skipped.
pub fn find(text: &str, tags: &Tags) -> Vec<Todo> {
    let mut todos = Vec::new();
    if tags.is_empty() {
        return todos;
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() && todos.len() < MAX_PER_FILE {
        match (bytes[index], bytes.get(index + 1)) {
            (b'/', Some(b'/')) => {
                let end = find_byte(bytes, index + 2, b'\n');
                in_comment(bytes, index + 2, end, false, tags, &mut todos);
                index = end;
            }
            (b'/', Some(b'*')) => {
                let (end, after) = match find_pair(bytes, index + 2, b'*', b'/') {
                    Some(end) => (end, end + 2),
                    None => (bytes.len(), bytes.len()),
                };
                in_comment(bytes, index + 2, end, true, tags, &mut todos);
                index = after;
            }
            (b'"', _) if bytes[index..].starts_with(b"\"\"\"") => {
                index = text_block_end(bytes, index + 3);
            }
            (quote @ (b'"' | b'\''), _) => index = literal_end(bytes, index + 1, quote),
            _ => index += 1,
        }
    }
    todos.truncate(MAX_PER_FILE);
    todos
}

/// The index of the first `byte` at or after `from`, else the end.
fn find_byte(bytes: &[u8], from: usize, byte: u8) -> usize {
    bytes[from..]
        .iter()
        .position(|&b| b == byte)
        .map_or(bytes.len(), |offset| from + offset)
}

/// The index of the first `first` followed by `second` at or after `from`.
fn find_pair(bytes: &[u8], from: usize, first: u8, second: u8) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(2)
        .position(|pair| pair[0] == first && pair[1] == second)
        .map(|offset| from + offset)
}

/// The end of a string or character literal whose content starts at
/// `from`. A literal that is still being typed ends with its line.
fn literal_end(bytes: &[u8], mut index: usize, quote: u8) -> usize {
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'\n' => return index,
            byte if byte == quote => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The end of a text block whose content starts at `from`.
fn text_block_end(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
        } else if bytes[index..].starts_with(b"\"\"\"") {
            return index + 3;
        } else {
            index += 1;
        }
    }
    bytes.len()
}

/// Collect the tags in the comment text `bytes[start..end]`. A tag's text
/// ends at the end of its line or at the next tag on the line.
fn in_comment(
    bytes: &[u8],
    start: usize,
    end: usize,
    block: bool,
    tags: &Tags,
    todos: &mut Vec<Todo>,
) {
    let mut line_start = start;
    while line_start < end && todos.len() < MAX_PER_FILE {
        let line_end = find_byte(&bytes[..end], line_start, b'\n');
        let line = &bytes[line_start..line_end];
        let mut found: Vec<usize> = Vec::new();
        let mut index = 0;
        while index < line.len() {
            match tags.at(line, index) {
                Some(length) => {
                    found.push(index);
                    index += length;
                }
                None => index += 1,
            }
        }
        for (position, &tag_start) in found.iter().enumerate() {
            let text_end = found.get(position + 1).copied().unwrap_or(line.len());
            let text = trim_end(&line[tag_start..text_end], block);
            todos.push(Todo {
                start: line_start + tag_start,
                end: line_start + tag_start + text.len(),
            });
        }
        line_start = line_end + 1;
    }
}

/// `text` without trailing whitespace, and in a block comment without the
/// stars that close it (`/* TODO x **/`).
fn trim_end(text: &[u8], block: bool) -> &[u8] {
    let mut end = text.len();
    while end > 0 && (text[end - 1].is_ascii_whitespace() || block && text[end - 1] == b'*') {
        end -= 1;
    }
    &text[..end]
}

/// The LSP diagnostics for the tags in `text`.
pub fn diagnostics(text: &str, tags: &Tags) -> Vec<Value> {
    let mut positions = Positions::new(text);
    find(text, tags)
        .into_iter()
        .map(|todo| {
            let start = positions.at(todo.start);
            let end = positions.at(todo.end);
            json!({
                "range": { "start": start, "end": end },
                "severity": INFORMATION,
                "source": SOURCE,
                "message": &text[todo.start..todo.end],
            })
        })
        .collect()
}

/// Converts increasing byte offsets into LSP positions (line and UTF-16
/// column) in a single pass over the text.
struct Positions<'a> {
    text: &'a str,
    offset: usize,
    line: usize,
    line_start: usize,
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            offset: 0,
            line: 0,
            line_start: 0,
        }
    }

    /// The position of `offset`, which is not before the previous one.
    fn at(&mut self, offset: usize) -> Value {
        for (index, byte) in self.text.as_bytes()[self.offset..offset].iter().enumerate() {
            if *byte == b'\n' {
                self.line += 1;
                self.line_start = self.offset + index + 1;
            }
        }
        self.offset = offset;
        let character = self.text[self.line_start..offset].encode_utf16().count();
        json!({ "line": self.line, "character": character })
    }
}

/// Adds the tags of open Java files to the server's diagnostics. Clones
/// share their state: the editor-input side registers requests and tracks
/// versions, the server-output side completes the answers.
#[derive(Clone)]
pub struct TodoDiagnostics {
    inner: Arc<Inner>,
}

struct Inner {
    tags: Tags,
    /// The mirrored text of open Java files ([`crate::java_files`]).
    documents: Documents,
    state: Mutex<State>,
    /// The number of entries in [`State::requests`], read without the lock.
    pending: AtomicUsize,
}

#[derive(Default)]
struct State {
    files: HashMap<String, File>,
    /// Pull requests the server has not answered yet: the file and the
    /// diagnostics for the text the editor asked about.
    requests: HashMap<Value, (String, Arc<Vec<Value>>)>,
}

#[derive(Default)]
struct File {
    version: Option<i64>,
    /// The diagnostics of this version, once a scan was needed.
    todos: Option<Arc<Vec<Value>>>,
    /// The server's last full pull answer, to turn an `unchanged` answer
    /// into a full one when only the tags changed.
    report: Option<Report>,
}

struct Report {
    result_id: Value,
    items: Vec<Value>,
    todos: Arc<Vec<Value>>,
}

impl TodoDiagnostics {
    pub fn new(tags: Tags, documents: Documents) -> Self {
        Self {
            inner: Arc::new(Inner {
                tags,
                documents,
                state: Mutex::default(),
                pending: AtomicUsize::new(0),
            }),
        }
    }

    /// Follow a lifecycle notification of the Java file `uri`, after the
    /// mirrored text was updated.
    pub fn track(&self, uri: &str, message: &Value) {
        let version = message
            .pointer("/params/textDocument/version")
            .and_then(Value::as_i64);
        let mut state = self.inner.state.lock().unwrap();
        match message["method"].as_str() {
            Some("textDocument/didOpen") => {
                state.files.insert(
                    uri.to_string(),
                    File {
                        version,
                        ..File::default()
                    },
                );
            }
            Some("textDocument/didChange") => {
                if let Some(file) = state.files.get_mut(uri) {
                    file.version = version;
                    file.todos = None;
                }
            }
            _ => {
                state.files.remove(uri);
            }
        }
    }

    /// The editor asks for the diagnostics of the Java file `uri`: remember
    /// the tags in its current text for the answer.
    pub fn request(&self, uri: &str, message: &Value) {
        let Some(id) = message.get("id") else {
            return;
        };
        let Some(todos) = self.todos(uri) else {
            return;
        };
        let mut state = self.inner.state.lock().unwrap();
        if state.requests.len() >= MAX_PENDING {
            state.requests.clear();
        }
        state.requests.insert(id.clone(), (uri.to_string(), todos));
        self.inner
            .pending
            .store(state.requests.len(), Ordering::Relaxed);
    }

    /// Whether a server message may need tags added, without parsing it.
    pub fn may_concern(&self, raw: &[u8]) -> bool {
        let is_publish = contains_subslice(raw, b"textDocument/publishDiagnostics")
            && contains_subslice(raw, b".java\"");
        let may_answer = self.inner.pending.load(Ordering::Relaxed) > 0
            && raw_has_id(raw)
            && (contains_subslice(raw, b"\"kind\"") || contains_subslice(raw, b"\"error\""));
        is_publish || may_answer
    }

    /// Add the tags to a server message; returns whether it changed.
    pub fn complete(&self, message: &mut Value) -> bool {
        if message["method"] == "textDocument/publishDiagnostics" {
            return self.complete_publish(message);
        }
        if message.get("method").is_none() {
            return self.complete_answer(message);
        }
        false
    }

    fn complete_answer(&self, message: &mut Value) -> bool {
        let Some(id) = message.get("id") else {
            return false;
        };
        let mut state = self.inner.state.lock().unwrap();
        let Some((uri, todos)) = state.requests.remove(id) else {
            return false;
        };
        self.inner
            .pending
            .store(state.requests.len(), Ordering::Relaxed);
        let Some(file) = state.files.get_mut(&uri) else {
            return false;
        };
        let Some(result) = message
            .get_mut("result")
            .filter(|result| result.is_object())
        else {
            return false;
        };
        match result["kind"].as_str() {
            Some("full") => {
                // Without a result id the server cannot answer `unchanged`
                // later, so its items need not be kept.
                file.report = (!result["resultId"].is_null()).then(|| Report {
                    result_id: result["resultId"].clone(),
                    items: result["items"].as_array().cloned().unwrap_or_default(),
                    todos: Arc::clone(&todos),
                });
                if todos.is_empty() {
                    return false;
                }
                match result["items"].as_array_mut() {
                    Some(items) => items.extend(todos.iter().cloned()),
                    None => result["items"] = Value::Array(todos.to_vec()),
                }
                true
            }
            Some("unchanged") => {
                // The server's diagnostics are the same as in its last full
                // answer; the editor keeps that answer, with its tags.
                let Some(report) = file
                    .report
                    .as_mut()
                    .filter(|report| report.result_id == result["resultId"])
                else {
                    return false;
                };
                if Arc::ptr_eq(&report.todos, &todos) || report.todos == todos {
                    return false;
                }
                let mut items = report.items.clone();
                items.extend(todos.iter().cloned());
                report.todos = todos;
                *result = json!({
                    "kind": "full",
                    "resultId": report.result_id,
                    "items": items,
                });
                true
            }
            _ => false,
        }
    }

    fn complete_publish(&self, message: &mut Value) -> bool {
        let Some(uri) = message
            .pointer("/params/uri")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return false;
        };
        {
            let state = self.inner.state.lock().unwrap();
            let Some(file) = state.files.get(&uri) else {
                return false;
            };
            // Positions in an older version than the mirrored text would
            // land in the wrong place.
            let version = message.pointer("/params/version").and_then(Value::as_i64);
            if version.is_some() && version != file.version {
                return false;
            }
        }
        let Some(todos) = self.todos(&uri).filter(|todos| !todos.is_empty()) else {
            return false;
        };
        match message
            .pointer_mut("/params/diagnostics")
            .and_then(Value::as_array_mut)
        {
            Some(diagnostics) => {
                diagnostics.extend(todos.iter().cloned());
                true
            }
            None => false,
        }
    }

    /// The diagnostics for the current text of `uri`, scanned at most once
    /// per version.
    fn todos(&self, uri: &str) -> Option<Arc<Vec<Value>>> {
        let version = {
            let state = self.inner.state.lock().unwrap();
            let file = state.files.get(uri)?;
            if let Some(todos) = &file.todos {
                return Some(Arc::clone(todos));
            }
            file.version
        };
        let todos = {
            let documents = self.inner.documents.lock().unwrap();
            Arc::new(diagnostics(documents.get(uri)?, &self.inner.tags))
        };
        let mut state = self.inner.state.lock().unwrap();
        if let Some(file) = state
            .files
            .get_mut(uri)
            .filter(|file| file.version == version)
        {
            file.todos = Some(Arc::clone(&todos));
        }
        Some(todos)
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.inner.state.lock().unwrap().requests.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::track;
    use proxy_common::encode_lsp;

    fn tags(tags: &[&str]) -> Tags {
        Tags::new(&tags.iter().map(|tag| tag.to_string()).collect::<Vec<_>>())
    }

    fn default_tags() -> Tags {
        tags(&["TODO", "FIXME", "XXX"])
    }

    /// The text of every tag found in `text`.
    fn found(text: &str) -> Vec<&str> {
        find(text, &default_tags())
            .into_iter()
            .map(|todo| &text[todo.start..todo.end])
            .collect()
    }

    #[test]
    fn finds_tags_in_line_and_block_comments() {
        let text = "\
class A {
    // TODO: rename this
    int a; // FIXME later
    /* XXX in a block */
    /**
     * Docs.
     * TODO write more docs
     */
    void m() {} //TODO
}
";
        assert_eq!(
            found(text),
            [
                "TODO: rename this",
                "FIXME later",
                "XXX in a block",
                "TODO write more docs",
                "TODO"
            ]
        );
    }

    #[test]
    fn ignores_tags_outside_comments() {
        let text = r#"
class A {
    String s = "// TODO not a comment";
    String t = "a \" // TODO still a string";
    char c = '"'; // TODO after a char literal
    String block = """
        // TODO inside a text block
        \""" // TODO still inside
        """; // FIXME after the text block
    int TODO = 1;
}
"#;
        assert_eq!(
            found(text),
            ["TODO after a char literal", "FIXME after the text block"]
        );
    }

    #[test]
    fn tags_are_whole_words_and_case_sensitive() {
        let text = "\
// TODOS are not tags
// MY_TODO is not one either
// todo is lower case
// (TODO) counts, TODO: too
// ÄTODO is one word
";
        assert_eq!(found(text), ["TODO) counts,", "TODO: too"]);
    }

    #[test]
    fn each_tag_on_a_line_gets_its_own_text() {
        assert_eq!(
            found("// TODO first FIXME second\n"),
            ["TODO first", "FIXME second"]
        );
    }

    #[test]
    fn block_comment_tags_end_with_their_line_or_comment() {
        let text = "/* TODO one\n   TODO two */ int x; /* FIXME three **/";
        assert_eq!(found(text), ["TODO one", "TODO two", "FIXME three"]);
    }

    #[test]
    fn handles_crlf_unterminated_comments_and_empty_text() {
        assert_eq!(found("// TODO windows\r\nint a;\r\n"), ["TODO windows"]);
        assert_eq!(found("/* TODO still typing"), ["TODO still typing"]);
        assert_eq!(found("// TODO"), ["TODO"]);
        assert_eq!(
            found("String s = \"open\n// TODO next line"),
            ["TODO next line"]
        );
        assert!(found("").is_empty());
        assert!(found("/").is_empty());
    }

    #[test]
    fn uses_custom_tags_and_no_tags() {
        let custom = tags(&["@todo", "HACK", "TODO!"]);
        let text = "// @todo one\n// HACK two\n// TODO! three\n// TODO four\n";
        let found: Vec<&str> = find(text, &custom)
            .into_iter()
            .map(|todo| &text[todo.start..todo.end])
            .collect();
        assert_eq!(found, ["@todo one", "HACK two", "TODO! three"]);
        assert!(find(text, &tags(&[])).is_empty());
    }

    #[test]
    fn reports_at_most_a_limit_per_file() {
        let text = "// TODO\n".repeat(MAX_PER_FILE + 10);
        assert_eq!(find(&text, &default_tags()).len(), MAX_PER_FILE);
    }

    #[test]
    fn diagnostics_use_utf16_positions() {
        let text = "class A {\n    String s = \"😀\"; // TODO fix ä\n}\n";
        assert_eq!(
            diagnostics(text, &default_tags()),
            [json!({
                "range": {
                    "start": { "line": 1, "character": 24 },
                    "end": { "line": 1, "character": 34 }
                },
                "severity": 3,
                "source": "todo",
                "message": "TODO fix ä"
            })]
        );
    }

    const URI: &str = "file:///p/src/A.java";

    struct Fixture {
        documents: Documents,
        todo: TodoDiagnostics,
    }

    impl Fixture {
        fn new() -> Self {
            let documents = Documents::default();
            let todo = TodoDiagnostics::new(default_tags(), documents.clone());
            Self { documents, todo }
        }

        fn notify(&self, message: Value) {
            track(&mut self.documents.lock().unwrap(), URI, &message);
            self.todo.track(URI, &message);
        }

        fn open(&self, text: &str, version: i64) {
            self.notify(json!({
                "method": "textDocument/didOpen",
                "params": { "textDocument": { "uri": URI, "version": version, "text": text } }
            }));
        }

        fn change(&self, text: &str, version: i64) {
            self.notify(json!({
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": URI, "version": version },
                    "contentChanges": [{ "text": text }]
                }
            }));
        }

        fn request(&self, id: u64) {
            self.todo.request(
                URI,
                &json!({ "id": id, "method": "textDocument/diagnostic", "params": { "textDocument": { "uri": URI } } }),
            );
        }

        /// The server's answer to request `id` after the proxy saw it.
        fn answer(&self, id: u64, result: Value) -> Value {
            let mut message = json!({ "jsonrpc": "2.0", "id": id, "result": result });
            let raw = encode_lsp(&message).into_bytes();
            if self.todo.may_concern(&raw) {
                self.todo.complete(&mut message);
            }
            message
        }
    }

    fn messages(items: &Value) -> Vec<&str> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["message"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn adds_tags_to_full_pull_answers() {
        let fixture = Fixture::new();
        fixture.open("// TODO first\nclass A {}\n", 1);
        fixture.request(1);
        assert_eq!(fixture.todo.pending(), 1);

        let server_item = json!({ "message": "Unused import", "range": {} });
        let answer = fixture.answer(
            1,
            json!({ "kind": "full", "resultId": "r1", "items": [server_item] }),
        );
        assert_eq!(
            messages(&answer["result"]["items"]),
            ["Unused import", "TODO first"]
        );
        assert_eq!(fixture.todo.pending(), 0);
    }

    #[test]
    fn uses_the_text_of_the_request_not_of_the_answer() {
        let fixture = Fixture::new();
        fixture.open("// TODO old\n", 1);
        fixture.request(1);
        fixture.change("// FIXME new\n", 2);
        let answer = fixture.answer(1, json!({ "kind": "full", "items": [] }));
        assert_eq!(messages(&answer["result"]["items"]), ["TODO old"]);
    }

    #[test]
    fn unchanged_answers_become_full_when_only_the_tags_changed() {
        let fixture = Fixture::new();
        fixture.open("// TODO one\n", 1);
        fixture.request(1);
        let server_item = json!({ "message": "Warning", "range": {} });
        fixture.answer(
            1,
            json!({ "kind": "full", "resultId": "r1", "items": [server_item] }),
        );

        // Same tags: the editor keeps its last answer.
        fixture.change("// TODO one\n\n", 2);
        fixture.request(2);
        let same = json!({ "kind": "unchanged", "resultId": "r1" });
        assert_eq!(fixture.answer(2, same.clone())["result"], same);

        // New tags: a full answer with the server's last items.
        fixture.change("// TODO one\n// FIXME two\n", 3);
        fixture.request(3);
        let answer = fixture.answer(3, same.clone());
        assert_eq!(answer["result"]["kind"], "full");
        assert_eq!(answer["result"]["resultId"], "r1");
        assert_eq!(
            messages(&answer["result"]["items"]),
            ["Warning", "TODO one", "FIXME two"]
        );

        // An unknown result id is passed on.
        fixture.request(4);
        let other = json!({ "kind": "unchanged", "resultId": "r0" });
        assert_eq!(fixture.answer(4, other.clone())["result"], other);
    }

    #[test]
    fn error_answers_are_passed_on_and_forgotten() {
        let fixture = Fixture::new();
        fixture.open("// TODO\n", 1);
        fixture.request(1);
        let mut error = json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32800, "message": "Canceled" } });
        let raw = encode_lsp(&error).into_bytes();
        assert!(fixture.todo.may_concern(&raw));
        assert!(!fixture.todo.complete(&mut error));
        assert_eq!(fixture.todo.pending(), 0);
    }

    #[test]
    fn ignores_files_that_are_not_open_and_other_answers() {
        let fixture = Fixture::new();
        fixture.request(1);
        assert_eq!(fixture.todo.pending(), 0);

        fixture.open("// TODO\n", 1);
        let raw = encode_lsp(&json!({ "jsonrpc": "2.0", "id": 9, "result": { "kind": "full" } }))
            .into_bytes();
        assert!(!fixture.todo.may_concern(&raw), "nothing is pending");
        let mut other =
            json!({ "jsonrpc": "2.0", "id": 9, "result": { "kind": "full", "items": [] } });
        assert!(!fixture.todo.complete(&mut other));
    }

    #[test]
    fn scans_each_version_once() {
        let fixture = Fixture::new();
        fixture.open("// TODO\n", 1);
        let first = fixture.todo.todos(URI).unwrap();
        let again = fixture.todo.todos(URI).unwrap();
        assert!(Arc::ptr_eq(&first, &again));

        fixture.change("// FIXME\n", 2);
        let changed = fixture.todo.todos(URI).unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(messages(&json!(*changed)), ["FIXME"]);
    }

    #[test]
    fn closing_a_file_forgets_it() {
        let fixture = Fixture::new();
        fixture.open("// TODO\n", 1);
        fixture.notify(json!({
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": URI } }
        }));
        assert!(fixture.todo.todos(URI).is_none());
    }

    #[test]
    fn pending_requests_are_bounded() {
        let fixture = Fixture::new();
        fixture.open("// TODO\n", 1);
        for id in 0..(MAX_PENDING as u64 + 5) {
            fixture.request(id);
        }
        assert!(fixture.todo.pending() <= MAX_PENDING);
    }

    fn publish(version: Option<i64>, diagnostics: Value) -> Value {
        let mut params = json!({ "uri": URI, "diagnostics": diagnostics });
        if let Some(version) = version {
            params["version"] = json!(version);
        }
        json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params })
    }

    #[test]
    fn adds_tags_to_published_diagnostics_of_the_current_version() {
        let fixture = Fixture::new();
        fixture.open("// TODO first\n", 1);
        fixture.change("// TODO first\n// XXX second\n", 2);

        let mut current = publish(Some(2), json!([{ "message": "Error" }]));
        assert!(fixture.todo.may_concern(&encode_lsp(&current).into_bytes()));
        assert!(fixture.todo.complete(&mut current));
        assert_eq!(
            messages(&current["params"]["diagnostics"]),
            ["Error", "TODO first", "XXX second"]
        );

        let mut unversioned = publish(None, json!([]));
        assert!(fixture.todo.complete(&mut unversioned));
        assert_eq!(
            messages(&unversioned["params"]["diagnostics"]),
            ["TODO first", "XXX second"]
        );

        let mut older = publish(Some(1), json!([]));
        assert!(!fixture.todo.complete(&mut older));
        assert_eq!(older["params"]["diagnostics"], json!([]));
    }

    #[test]
    fn publishes_for_other_files_are_left_alone() {
        let fixture = Fixture::new();
        let mut message = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": "file:///p/B.java", "diagnostics": [] }
        });
        assert!(!fixture.todo.complete(&mut message));
    }
}
