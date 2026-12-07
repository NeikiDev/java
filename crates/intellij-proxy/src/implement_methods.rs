//! "Add unimplemented methods": a quick fix that adds the methods a class
//! still has to implement, named as in JDTLS.
//!
//! The IntelliJ server reports such a class (`class.must.implement.method`)
//! but leaves out IntelliJ IDEA's fix, which opens a dialog to pick the
//! methods. Its completion in a class body knows them, though: it offers
//! every method the class may implement or override as one item
//! (`public void run() {...}`), and inserting the item writes the whole
//! method with `@Override`, the parameter names, the generic types filled
//! in and the imports it needs.
//!
//! So when the editor asks for code actions on that diagnostic, the proxy
//! asks the server for completion at the end of the class body, without
//! changing the document, and resolves the items that add a method. It
//! keeps those that implement one: they are annotated with `@Override` and
//! do not call `super`, which an overriding method does in IntelliJ's
//! templates and an implementing one cannot. Their text becomes one edit
//! that adds all methods at the end of the class, and their imports another.
//!
//! The answer is kept per file revision and class, so moving the cursor over
//! the diagnostic asks the server once. A change to any Java file drops it:
//! the interface may have got another method.

use std::{
    collections::HashMap,
    io::Write,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::{
    code_generation::{is_requested, Layout, Member},
    completions::completion_items,
    documents::{offset_at, position_at},
    java_source::{code_only, hidden_regions, imports_edit},
    method_items::{is_identifier_char, SNIPPET, TEXT_FIELDS},
};
use proxy_common::side_channel::LspChannel;

/// The code of the server's diagnostic on a class, an anonymous class or an
/// enum constant that lacks a method (`CLASS_NO_ABSTRACT_METHOD` in
/// IntelliJ's `JavaErrorKinds`).
pub const MISSING_METHOD: &str = "class.must.implement.method";
const QUICKFIX: &str = "quickfix";
const TITLE: &str = "Add unimplemented methods";
/// What the server shows after a method that completion would write out.
const GENERATED_MEMBER: &str = "{...}";
/// Completion in a class body lists every type too, so it may take longer
/// than a lookup.
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(2);
/// How many items are resolved at the same time. A class that extends a
/// large class (a Swing component, `AbstractList`) is offered hundreds of
/// methods to override: one thread and one open request each would flood
/// the proxy and the server.
const PARALLEL_RESOLVES: usize = 8;
/// How long all resolves together may take, so the code actions menu does
/// not wait for hundreds of slow answers one after the other.
const RESOLVE_BUDGET: Duration = Duration::from_secs(6);
/// The keywords a class's header lists types after, separated by commas.
const SUPERTYPE_LISTS: [&str; 3] = ["extends", "implements", "permits"];
/// The first line of the body JDTLS writes (its `METHODBODY` template).
const STUB_COMMENT: &str = "// TODO Auto-generated method stub";

/// Whether a `textDocument/codeAction` request is about a class that lacks
/// methods, and quick fixes are wanted.
pub fn may_offer(params: &Value) -> bool {
    is_requested(QUICKFIX, params) && missing_method_diagnostic(params).is_some()
}

fn missing_method_diagnostic(params: &Value) -> Option<&Value> {
    let diagnostics = params.pointer("/context/diagnostics")?.as_array()?;
    diagnostics
        .iter()
        .find(|diagnostic| diagnostic["code"] == MISSING_METHOD)
}

/// The server's answers, per file: the action for one class at one
/// revision of the file.
#[derive(Clone, Default)]
pub struct ImplementMethods {
    cache: Arc<Mutex<HashMap<String, Cached>>>,
}

struct Cached {
    revision: u64,
    /// Where the diagnostic starts.
    class: usize,
    action: Option<Value>,
}

impl ImplementMethods {
    /// The "Add unimplemented methods" action for a
    /// `textDocument/codeAction` request with `params` in the file `uri`,
    /// whose text is `text` at `revision`.
    pub fn action<W: Write + Send>(
        &self,
        channel: &LspChannel<W>,
        text: &str,
        uri: &str,
        revision: u64,
        params: &Value,
    ) -> Option<Value> {
        if !may_offer(params) {
            return None;
        }
        let diagnostic = missing_method_diagnostic(params)?;
        let class = offset_at(text, diagnostic.pointer("/range/start")?)?;
        if let Some(cached) = self.cache.lock().unwrap().get(uri) {
            if cached.revision == revision && cached.class == class {
                return cached.action.clone();
            }
        }
        let body = ClassBody::at(text, class)?;
        let (methods, complete) = body.methods(channel, uri)?;
        let action = body.action(uri, diagnostic, &methods);
        // An answer that misses items (a resolve failed or the budget ran
        // out) is not kept, so the next request asks again.
        if !complete {
            return action;
        }
        // One answer per file: a request for another revision or class
        // replaces it.
        self.cache.lock().unwrap().insert(
            uri.to_string(),
            Cached {
                revision,
                class,
                action: action.clone(),
            },
        );
        action
    }

    /// A file was opened, changed or closed: all answers go, since the
    /// methods a class lacks are declared in other files.
    pub fn files_changed(&self) {
        self.cache.lock().unwrap().clear();
    }
}

/// The body of the class a diagnostic is on.
struct ClassBody<'a> {
    text: &'a str,
    open_brace: usize,
    close_brace: usize,
}

impl<'a> ClassBody<'a> {
    /// The body of the class whose declaration starts at `start`: from the
    /// first `{` outside parentheses (which skips `@A({1, 2})`) to the brace
    /// that closes it. The diagnostic is on a class's declaration, on the
    /// type of an anonymous class (`Runnable()` in `new Runnable() {`) or on
    /// an enum constant's name, so the body follows in each case but one: an
    /// enum constant without a body has none, and the next brace is another
    /// constant's or class's.
    fn at(text: &'a str, start: usize) -> Option<Self> {
        let code = code_only(text, &hidden_regions(text));
        let declaration = code.get(start..)?;
        let open_brace = start + body_brace(declaration)?;
        if lists_constants(&declaration[..open_brace - start]) {
            return None;
        }
        let mut depth = 0usize;
        for (offset, character) in code[open_brace..].char_indices() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(Self {
                            text,
                            open_brace,
                            close_brace: open_brace + offset,
                        });
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn layout(&self, fallback_unit: Option<&str>) -> Option<Layout> {
        Layout::of_body(self.text, self.open_brace, self.close_brace, fallback_unit)
    }

    /// The methods the class may implement, from the server's completion at
    /// the place the new members go, and whether every item was resolved.
    /// `None` when the server did not answer.
    fn methods<W: Write + Send>(
        &self,
        channel: &LspChannel<W>,
        uri: &str,
    ) -> Option<(Vec<Method>, bool)> {
        let position = position_at(self.text, self.layout(None)?.offset);
        let mut response = channel.send_request(
            "textDocument/completion".into(),
            json!({
                "textDocument": { "uri": uri },
                "position": position,
                // Invoked by hand, not by a typed character.
                "context": { "triggerKind": 1 }
            }),
            COMPLETION_TIMEOUT,
        );
        response.get("result")?;
        let Some(items) = completion_items(&mut response).map(std::mem::take) else {
            return Some((Vec::new(), true));
        };
        let candidates: Vec<Value> = items.into_iter().filter(adds_a_method).collect();
        let (resolved, complete) = resolve_all(channel, candidates);
        let mut methods: Vec<Method> = Vec::new();
        for method in resolved
            .iter()
            .filter_map(|item| Method::from_item(item, self.text))
            .filter(Method::implements)
            .map(Method::with_stub_body)
        {
            // Two interfaces may declare the same method: it is added once.
            if !methods.iter().any(|known| known.lines == method.lines) {
                methods.push(method);
            }
        }
        Some((methods, complete))
    }

    /// One action that adds all `methods` at the end of the class, with
    /// their imports. `None` when there are none.
    fn action(&self, uri: &str, diagnostic: &Value, methods: &[Method]) -> Option<Value> {
        let first = methods.first()?;
        let layout = self.layout(Some(&first.indent_unit))?;
        let members: Vec<Member> = methods.iter().map(Method::member).collect();
        let position = position_at(self.text, layout.offset);
        let insertion = json!({
            "range": { "start": position, "end": position },
            "newText": layout.rendered(&members),
        });
        let mut imports: Vec<&str> = methods
            .iter()
            .flat_map(|method| method.imports.iter().map(String::as_str))
            .collect();
        imports.sort_unstable();
        imports.dedup();
        let edits: Vec<Value> = imports_edit(self.text, &imports)
            .into_iter()
            .chain([insertion])
            .collect();
        Some(json!({
            "title": TITLE,
            "kind": QUICKFIX,
            "diagnostics": [diagnostic],
            "isPreferred": true,
            "edit": { "changes": { uri: edits } }
        }))
    }
}

/// Whether a completion item may write out a method: the server shows
/// `{...}` after its signature. Getters and setters for the class's fields
/// are shown the same way; [`Method::implements`] tells them apart once
/// their text is known.
fn adds_a_method(item: &Value) -> bool {
    let shown = [
        "/label",
        "/labelDetails/detail",
        "/labelDetails/description",
    ];
    shown.iter().any(|pointer| {
        item.pointer(pointer)
            .and_then(Value::as_str)
            .is_some_and(|shown| shown.contains(GENERATED_MEMBER))
    })
}

/// The `items` resolved, in their order, and whether all of them were.
/// At most [`PARALLEL_RESOLVES`] requests are open at a time, and none is
/// sent once [`RESOLVE_BUDGET`] is spent: the items left keep their listed
/// form.
fn resolve_all<W: Write + Send>(channel: &LspChannel<W>, items: Vec<Value>) -> (Vec<Value>, bool) {
    let deadline = Instant::now() + RESOLVE_BUDGET;
    let workers = PARALLEL_RESOLVES.min(items.len());
    let resolved = Mutex::new(Vec::with_capacity(items.len()));
    let queue = Mutex::new(items.into_iter().enumerate());
    let complete = AtomicBool::new(true);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| loop {
                    let Some((index, item)) = queue.lock().unwrap().next() else {
                        return;
                    };
                    let left = deadline.saturating_duration_since(Instant::now());
                    let (item, done) = if left.is_zero() {
                        (item, false)
                    } else {
                        resolve(channel, item, left.min(RESOLVE_TIMEOUT))
                    };
                    if !done {
                        complete.store(false, Ordering::Relaxed);
                    }
                    resolved.lock().unwrap().push((index, item));
                })
            })
            .collect();
        for handle in handles {
            if handle.join().is_err() {
                complete.store(false, Ordering::Relaxed);
            }
        }
    });
    let mut resolved = resolved.into_inner().unwrap_or_else(|e| e.into_inner());
    resolved.sort_unstable_by_key(|(index, _)| *index);
    let items = resolved.into_iter().map(|(_, item)| item).collect();
    (items, complete.into_inner())
}

/// The item with what resolving it added, and whether the server answered.
/// A resolved item that lacks a field of the listed one keeps that field; a
/// failed resolve keeps the listed item.
fn resolve<W: Write>(channel: &LspChannel<W>, item: Value, timeout: Duration) -> (Value, bool) {
    let mut response = channel.send_request("completionItem/resolve".into(), item.clone(), timeout);
    let Value::Object(mut resolved) = response["result"].take() else {
        return (item, response.get("error").is_none());
    };
    if let Value::Object(listed) = item {
        for (key, value) in listed {
            resolved.entry(key).or_insert(value);
        }
    }
    (Value::Object(resolved), true)
}

/// A method the server would write: its lines with their indentation inside
/// the method, and the classes it needs imported.
#[derive(Debug, PartialEq)]
struct Method {
    /// Each line's depth in [`Method::indent_unit`]s, and its text.
    lines: Vec<(usize, String)>,
    /// One level of indentation in the server's text.
    indent_unit: String,
    imports: Vec<String>,
}

impl Method {
    /// The method a resolved completion `item` inserts into `text`. `None`
    /// when the item does not hold a whole method with its body.
    fn from_item(item: &Value, text: &str) -> Option<Self> {
        let inserted = TEXT_FIELDS
            .iter()
            .find_map(|pointer| item.pointer(pointer)?.as_str())?;
        let inserted = if item["insertTextFormat"] == SNIPPET {
            plain_text(inserted)
        } else {
            inserted.to_string()
        };
        let source = inserted.replace("\r\n", "\n");
        let source = source.trim_matches('\n');
        if !is_whole_method(source) {
            return None;
        }
        let edits = item
            .get("additionalTextEdits")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let (lines, indent_unit) = relative_lines(source);
        Some(Self {
            lines,
            indent_unit,
            imports: added_imports(text, edits),
        })
    }

    /// The lines without their indentation, joined.
    fn source(&self) -> String {
        let lines: Vec<&str> = self.lines.iter().map(|(_, line)| line.as_str()).collect();
        lines.join("\n")
    }

    /// Whether the method implements an abstract one rather than override
    /// one with a body: it has `@Override` and does not call `super`.
    fn implements(&self) -> bool {
        let source = self.source();
        let code = code_only(&source, &hidden_regions(&source));
        let annotated = code
            .split_whitespace()
            .any(|word| word == "@Override" || word == "@java.lang.Override");
        annotated && !code.contains("super.")
    }

    /// The method with the body JDTLS writes instead of the server's
    /// `return 0;`: a `TODO` and an exception that names the method, so a
    /// method left as it is fails when called instead of returning a
    /// default value. Unchanged when its name or body is not found.
    fn with_stub_body(self) -> Self {
        match self.stub_lines() {
            Some(lines) => Self { lines, ..self },
            None => self,
        }
    }

    fn stub_lines(&self) -> Option<Vec<(usize, String)>> {
        let source = self.source();
        let code = code_only(&source, &hidden_regions(&source));
        let open = body_brace(&code)?;
        let name = method_name(&code[..open])?;
        let open_line = source[..open].matches('\n').count();
        let line_start = source[..open].rfind('\n').map_or(0, |index| index + 1);
        let mut lines = self.lines[..open_line].to_vec();
        lines.push((
            self.lines[open_line].0,
            source[line_start..=open].to_string(),
        ));
        lines.push((1, STUB_COMMENT.to_string()));
        lines.push((
            1,
            format!("throw new UnsupportedOperationException(\"Unimplemented method '{name}'\");"),
        ));
        lines.push((0, "}".to_string()));
        Some(lines)
    }

    fn member(&self) -> Member {
        self.lines.clone()
    }
}

/// The first `{` in `code` outside parentheses (which skips `@A({1, 2})`),
/// where a class or method body starts. `None` when a `;` ends the
/// declaration first, or the `}` of the body around it.
fn body_brace(code: &str) -> Option<usize> {
    let mut parentheses = 0usize;
    for (offset, character) in code.char_indices() {
        match character {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            ';' | '}' if parentheses == 0 => return None,
            '{' if parentheses == 0 => return Some(offset),
            _ => {}
        }
    }
    None
}

/// Whether `header`, the code from a diagnostic to the next body, goes on to
/// another enum constant: it has a comma outside parentheses and type
/// arguments, and no list of supertypes that the comma could be in.
fn lists_constants(header: &str) -> bool {
    let mut parentheses = 0usize;
    let mut angles = 0usize;
    let mut comma = None;
    for (offset, character) in header.char_indices() {
        match character {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            // A `>` inside parentheses may be a lambda's arrow.
            '<' if parentheses == 0 => angles += 1,
            '>' if parentheses == 0 => angles = angles.saturating_sub(1),
            ',' if parentheses == 0 && angles == 0 => {
                comma = Some(offset);
                break;
            }
            _ => {}
        }
    }
    let Some(comma) = comma else {
        return false;
    };
    !header[..comma]
        .split(|character| !is_identifier_char(character))
        .any(|word| SUPERTYPE_LISTS.contains(&word))
}

/// The name of the method a `signature` declares: the word before its
/// parameter list, the last parenthesized group (a `throws` clause has
/// none).
fn method_name(signature: &str) -> Option<&str> {
    let close = signature.rfind(')')?;
    let mut depth = 0usize;
    let mut open = None;
    for (offset, character) in signature[..=close].char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    open = Some(offset);
                    break;
                }
            }
            _ => {}
        }
    }
    let before = signature[..open?].trim_end();
    let start = before
        .char_indices()
        .rev()
        .find(|&(_, character)| !is_identifier_char(character))
        .map_or(0, |(offset, character)| offset + character.len_utf8());
    let name = &before[start..];
    (!name.is_empty()).then_some(name)
}

/// Whether `source` is a method with its body: it ends with the `}` that
/// closes the first `{`.
fn is_whole_method(source: &str) -> bool {
    let code = code_only(source, &hidden_regions(source));
    let code = code.trim_end();
    if !code.ends_with('}') {
        return false;
    }
    let mut depth = 0usize;
    for (offset, character) in code.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                let Some(inside) = depth.checked_sub(1) else {
                    return false;
                };
                depth = inside;
                if depth == 0 {
                    return offset == code.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

/// The lines of `source` with their depth inside the method, and the
/// server's indentation unit. The first line may start at the cursor while
/// the others carry the indentation of the class body: the closing brace's
/// line shows how far the method itself is indented.
fn relative_lines(source: &str) -> (Vec<(usize, String)>, String) {
    let lines: Vec<&str> = source.lines().collect();
    let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let last = lines.last().copied().unwrap_or("");
    let base = &last[..indent(last)];
    let relative: Vec<&str> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| match index {
            0 => line.trim_start(),
            _ => line.strip_prefix(base).unwrap_or_else(|| line.trim_start()),
        })
        .collect();
    let unit = relative
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| &line[..indent(line)])
        .filter(|indent| !indent.is_empty())
        .min_by_key(|indent| (!indent.starts_with('\t'), indent.len()))
        .map(|indent| {
            if indent.starts_with('\t') {
                "\t".to_string()
            } else {
                indent.to_string()
            }
        })
        .unwrap_or_else(|| "    ".to_string());
    let lines = relative
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                return (0, String::new());
            }
            let mut rest = line.trim_end();
            let mut depth = 0;
            while let Some(inner) = rest.strip_prefix(unit.as_str()) {
                depth += 1;
                rest = inner;
            }
            (depth, rest.to_string())
        })
        .collect();
    (lines, unit)
}

/// The classes the `edits` import into `text`: the imports the edited text
/// has and `text` has not. How the server shapes the edits (one import per
/// edit or a rewritten import list) does not matter.
fn added_imports(text: &str, edits: &[Value]) -> Vec<String> {
    let Some(edited) = applied(text, edits) else {
        return Vec::new();
    };
    let imports = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("import "))
            .filter_map(|line| line.strip_suffix(';'))
            .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    };
    let before = imports(text);
    imports(&edited)
        .into_iter()
        .filter(|import| !before.contains(import))
        .collect()
}

/// `text` with the text `edits` applied. They all refer to `text`, so they
/// are applied from the last to the first. `None` if they overlap.
fn applied(text: &str, edits: &[Value]) -> Option<String> {
    let mut ranges = Vec::new();
    for edit in edits {
        let start = offset_at(text, edit.pointer("/range/start")?)?;
        let end = offset_at(text, edit.pointer("/range/end")?)?;
        let new_text = edit.get("newText")?.as_str()?;
        if start > end {
            return None;
        }
        ranges.push((start, end, new_text));
    }
    // Edits at the same place keep their order.
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return None;
    }
    let mut edited = text.to_string();
    for (start, end, new_text) in ranges.into_iter().rev() {
        edited.replace_range(start..end, new_text);
    }
    Some(edited)
}

/// A snippet as the text it inserts: tab stops are dropped, placeholders
/// keep their default text, choices their first value, escapes their
/// character.
fn plain_text(snippet: &str) -> String {
    let mut plain = String::with_capacity(snippet.len());
    let mut characters = snippet.chars().peekable();
    take_snippet(&mut characters, &mut plain, false);
    plain
}

/// Read snippet syntax into `plain` until the end, or until the `}` that
/// closes a placeholder when `in_placeholder`.
fn take_snippet(
    characters: &mut std::iter::Peekable<std::str::Chars>,
    plain: &mut String,
    in_placeholder: bool,
) {
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.peek() {
                Some('$' | '}' | '\\' | ',' | '|') => plain.extend(characters.next()),
                _ => plain.push('\\'),
            },
            '}' if in_placeholder => return,
            '$' => match characters.peek() {
                Some('{') => {
                    characters.next();
                    take_placeholder(characters, plain);
                }
                Some(next) if next.is_ascii_alphanumeric() || *next == '_' => {
                    while characters
                        .peek()
                        .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_')
                    {
                        characters.next();
                    }
                }
                _ => plain.push('$'),
            },
            _ => plain.push(character),
        }
    }
}

/// After `${`: a tab stop `${1}`, a placeholder `${1:text}`, a choice
/// `${1|a,b|}` or a variable `${NAME:text}`.
fn take_placeholder(characters: &mut std::iter::Peekable<std::str::Chars>, plain: &mut String) {
    while characters
        .peek()
        .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_')
    {
        characters.next();
    }
    match characters.next() {
        Some(':') => take_snippet(characters, plain, true),
        Some('|') => {
            let mut first = true;
            while let Some(character) = characters.next() {
                match character {
                    '\\' => {
                        let escaped = characters.next();
                        if first {
                            plain.extend(escaped);
                        }
                    }
                    ',' => first = false,
                    '|' => {
                        // The closing `}`.
                        characters.next();
                        return;
                    }
                    _ if first => plain.push(character),
                    _ => {}
                }
            }
        }
        // `}` ends a bare tab stop; anything else is not snippet syntax.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;

    fn action_params(diagnostics: Value, only: Option<Value>) -> Value {
        let mut context = json!({ "diagnostics": diagnostics });
        if let Some(only) = only {
            context["only"] = only;
        }
        json!({ "range": { "start": position(0, 0), "end": position(0, 0) }, "context": context })
    }

    fn missing(start: Value) -> Value {
        json!({ "range": { "start": start, "end": start }, "code": MISSING_METHOD, "message": "..." })
    }

    #[test]
    fn offered_on_the_diagnostic_when_quick_fixes_are_wanted() {
        let diagnostic = missing(position(0, 0));
        assert!(may_offer(&action_params(json!([diagnostic]), None)));
        assert!(may_offer(&action_params(
            json!([diagnostic]),
            Some(json!(["quickfix"]))
        )));
        assert!(!may_offer(&action_params(
            json!([diagnostic]),
            Some(json!(["source.organizeImports"]))
        )));
        let other = json!({ "code": "unused.import", "range": diagnostic["range"] });
        assert!(!may_offer(&action_params(json!([other]), None)));
        assert!(!may_offer(&action_params(json!([]), None)));
    }

    fn body_of(text: &str, at: &str) -> Option<(usize, usize)> {
        let body = ClassBody::at(text, text.find(at)?)?;
        Some((body.open_brace, body.close_brace))
    }

    #[test]
    fn the_body_follows_the_declaration() {
        let class = "@A({1}) class B implements Comparator<String> { void x() {} }\n";
        let open = class.find("> {").unwrap() + 2;
        assert_eq!(body_of(class, "@A"), Some((open, class.len() - 2)));
        assert_eq!(body_of(class, "class"), Some((open, class.len() - 2)));

        let anonymous = "class C {\n  Runnable r = new Runnable() { /* } */ };\n}\n";
        let open = anonymous.find("() {").unwrap() + 3;
        let close = anonymous.find(" };").unwrap() + 1;
        assert_eq!(body_of(anonymous, "Runnable()"), Some((open, close)));

        let constant = "enum E {\n  A(1) {\n  },\n  B;\n  abstract void x();\n}\n";
        let open = constant.find("A(1) {").unwrap() + 5;
        let close = constant.find("},").unwrap();
        assert_eq!(body_of(constant, "A(1)"), Some((open, close)));
        // A constant without a body has nothing to add methods to.
        assert_eq!(body_of(constant, "B;"), None);
        assert_eq!(body_of("class D {", "class"), None);
    }

    #[test]
    fn braces_in_a_text_block_are_not_the_bodys() {
        let text = "class A implements Runnable {\n    String json = \"\"\"\n        }\n        \"\"\";\n}\n";
        assert_eq!(body_of(text, "class"), Some((28, text.len() - 2)));
    }

    #[test]
    fn a_constant_without_a_body_does_not_take_the_next_ones() {
        let constants = "enum E {\n  A, B(x -> 1, 2) {\n  }, C;\n  abstract void x();\n}\n";
        assert_eq!(body_of(constants, "A,"), None);
        let open = constants.find("2) {").unwrap() + 3;
        let close = constants.find("},").unwrap();
        assert_eq!(body_of(constants, "B("), Some((open, close)));
        // The last constant of an enum that ends without a `;`.
        let last = "enum E implements Runnable {\n  A\n}\nclass F {\n}\n";
        assert_eq!(body_of(last, "A\n"), None);
        // Commas in a class's header are not a list of constants.
        let class = "class B<K, V> extends Base<K, V> implements Runnable, Closeable {\n}\n";
        assert!(body_of(class, "class").is_some());
        let sealed = "sealed class S permits A, B {\n}\n";
        assert!(body_of(sealed, "sealed").is_some());
        let anonymous = "Map<K, V> m = new AbstractMap<K, V>() {\n};\n";
        assert!(body_of(anonymous, "AbstractMap").is_some());
    }

    #[test]
    fn a_wrapped_header_does_not_indent_the_methods() {
        let text = "public class Task\n        implements Runnable {\n    private int calls;\n}\n";
        let body = ClassBody::at(text, 0).unwrap();
        let run = item(
            "public void run() {...}",
            "@Override\npublic void run() {\n    go();\n}",
        );
        let methods = vec![Method::from_item(&run, text).unwrap()];
        let action = body.action("file:///Task.java", &missing(position(0, 0)), &methods);
        let edit = &action.unwrap()["edit"]["changes"]["file:///Task.java"][0];
        assert_eq!(
            edit["newText"],
            json!("\n    @Override\n    public void run() {\n        go();\n    }\n")
        );
    }

    #[test]
    fn snippets_become_plain_text() {
        assert_eq!(plain_text("run() {\n    $0\n}"), "run() {\n    \n}");
        assert_eq!(plain_text("${1:return ${2:null}};$0"), "return null;");
        assert_eq!(plain_text("a${1|one,two|}b${2}c"), "aonebc");
        assert_eq!(plain_text("\\$x \\} \\\\ $"), "$x } \\ $");
        assert_eq!(plain_text("${TM_SELECTED_TEXT:x}"), "x");
    }

    #[test]
    fn methods_keep_their_inner_indentation() {
        let source = "@Override\n    public int compare(Order a, Order b) {\n        \
                      if (a == b) {\n            return 0;\n        }\n\n        \
                      return 1;\n    }";
        let (lines, unit) = relative_lines(source);
        assert_eq!(unit, "    ");
        assert_eq!(
            lines,
            [
                (0, "@Override".to_string()),
                (0, "public int compare(Order a, Order b) {".to_string()),
                (1, "if (a == b) {".to_string()),
                (2, "return 0;".to_string()),
                (1, "}".to_string()),
                (0, String::new()),
                (1, "return 1;".to_string()),
                (0, "}".to_string()),
            ]
        );
        let tabs = "@Override\n\tpublic void run() {\n\t\tgo();\n\t}";
        let (lines, unit) = relative_lines(tabs);
        assert_eq!(unit, "\t");
        assert_eq!(lines[2], (1, "go();".to_string()));
        // Relative to the first line, as text inserted at a cursor in
        // column 0 would be.
        let unindented = "@Override\npublic void run() {\n  go();\n}";
        let (lines, unit) = relative_lines(unindented);
        assert_eq!(unit, "  ");
        assert_eq!(lines[2], (1, "go();".to_string()));
    }

    #[test]
    fn only_whole_methods_are_taken() {
        assert!(is_whole_method("@Override\nvoid run() {\n}"));
        assert!(is_whole_method("int x() { return \"}\".length(); }"));
        assert!(!is_whole_method("run"));
        assert!(!is_whole_method("void run() {"));
        assert!(!is_whole_method("void run() {} }"));
        assert!(!is_whole_method("}"));
    }

    fn stub(source: &str) -> Vec<(usize, String)> {
        let (lines, indent_unit) = relative_lines(source);
        let method = Method {
            lines,
            indent_unit,
            imports: Vec::new(),
        };
        method.with_stub_body().lines
    }

    fn stub_body(name: &str) -> [(usize, String); 3] {
        [
            (1, STUB_COMMENT.to_string()),
            (
                1,
                format!(
                    "throw new UnsupportedOperationException(\"Unimplemented method '{name}'\");"
                ),
            ),
            (0, "}".to_string()),
        ]
    }

    #[test]
    fn the_body_is_the_one_jdtls_writes() {
        let lines = stub("@Override\npublic int compare(Order o1, Order o2) {\n    return 0;\n}");
        assert_eq!(
            lines[..2],
            [
                (0, "@Override".to_string()),
                (0, "public int compare(Order o1, Order o2) {".to_string()),
            ]
        );
        assert_eq!(lines[2..], stub_body("compare"));

        // An empty `void` body, and a `throws` clause after the parameters.
        let lines = stub("@Override\npublic void run() throws Exception {\n\n}");
        assert_eq!(
            lines[1],
            (0, "public void run() throws Exception {".to_string())
        );
        assert_eq!(lines[2..], stub_body("run"));

        // The signature over several lines, annotated parameters, and the
        // body on the line of the brace.
        let lines = stub(
            "@Override\n@SuppressWarnings(\"unchecked\")\npublic <T> List<T> find(@Nullable String name,\n        int limit) { return List.of();\n}",
        );
        assert_eq!(lines[3].1, "int limit) {");
        assert_eq!(lines[4..], stub_body("find"));
    }

    #[test]
    fn brackets_in_comments_and_literals_are_not_the_signatures() {
        // A comment and a string with brackets before the body, `throws` on
        // a line of its own and the brace on the next.
        let lines = stub(
            "@Override\n@Named(\"a) {\") // {\npublic void close(@Size(max = 2) char[] /* ( */ c)\n        throws IOException, TimeoutException\n{\n    char open = '{';\n}",
        );
        assert_eq!(lines[3].1, "throws IOException, TimeoutException");
        assert_eq!(lines[4], (0, "{".to_string()));
        assert_eq!(lines[5..], stub_body("close"));

        // A whole method on one line, and a name that is not ASCII.
        let lines = stub("@Override public int gr\u{f6}\u{df}e$() { return 0; }");
        assert_eq!(lines[0].1, "@Override public int gr\u{f6}\u{df}e$() {");
        assert_eq!(lines[1..], stub_body("gr\u{f6}\u{df}e$"));

        // Parentheses in the return type's annotation and in a parameter's.
        assert_eq!(
            method_name("public @Size(max = 5) List<String> names(@A(b = @C(1)) int x) throws E"),
            Some("names")
        );
        assert_eq!(method_name("public int size ()"), Some("size"));
        assert_eq!(method_name("@Override"), None);
    }

    #[test]
    fn a_method_without_a_name_keeps_its_body() {
        let source = "@Override\n{\n    return 0;\n}";
        let (lines, _) = relative_lines(source);
        assert_eq!(stub(source), lines);
        assert_eq!(
            method_name("public int compare(Order o1, Order o2)"),
            Some("compare")
        );
        assert_eq!(method_name("void run() throws IOException"), Some("run"));
        assert_eq!(body_brace("@A({1}) void run() {"), Some(19));
        assert_eq!(body_brace("void run();"), None);
    }

    #[test]
    fn imports_are_read_from_the_edited_text() {
        let text = "package a;\n\nimport java.util.Map;\n\nclass B {}\n";
        // One import added after the existing one.
        let added = [json!({
            "range": { "start": position(2, 22), "end": position(2, 22) },
            "newText": "\nimport java.util.List;"
        })];
        assert_eq!(added_imports(text, &added), ["java.util.List"]);
        // The whole import list rewritten, with a static import.
        let rewritten = [json!({
            "range": { "start": position(2, 0), "end": position(2, 22) },
            "newText": "import java.util.List;\nimport java.util.Map;\nimport static java.util.Objects.requireNonNull;"
        })];
        assert_eq!(
            added_imports(text, &rewritten),
            ["java.util.List", "static java.util.Objects.requireNonNull"]
        );
        let overlapping = [rewritten[0].clone(), rewritten[0].clone()];
        assert!(added_imports(text, &overlapping).is_empty());
        assert!(added_imports(text, &[]).is_empty());
    }

    fn item(label: &str, text: &str) -> Value {
        json!({ "label": label, "kind": 2, "insertTextFormat": SNIPPET, "textEdit": {
            "range": { "start": position(1, 0), "end": position(1, 0) },
            "newText": text
        } })
    }

    #[test]
    fn implemented_methods_are_told_from_overridden_ones() {
        let text = "class B implements Runnable {\n}\n";
        let implemented = item(
            "public void run() {...}",
            "@Override\npublic void run() {\n    $0\n}",
        );
        let method = Method::from_item(&implemented, text).unwrap();
        assert!(method.implements());
        let overridden = item(
            "public String toString() {...}",
            "@Override\npublic String toString() {\n    return super.toString();$0\n}",
        );
        assert!(!Method::from_item(&overridden, text).unwrap().implements());
        let default_method = item(
            "public void close() {...}",
            "@Override\npublic void close() {\n    Closeable.super.close();\n}",
        );
        assert!(!Method::from_item(&default_method, text)
            .unwrap()
            .implements());
        // A getter for a field is shown like the others, without @Override.
        let getter = item(
            "public int getX() {...}",
            "public int getX() {\n    return x;\n}",
        );
        assert!(!Method::from_item(&getter, text).unwrap().implements());
        // `super` in a comment does not count.
        let commented = item(
            "public void run() {...}",
            "@Override\npublic void run() {\n    // not super.run()\n}",
        );
        assert!(Method::from_item(&commented, text).unwrap().implements());
        // Only the name: the server would write the rest later.
        assert_eq!(Method::from_item(&item("run", "run"), text), None);
        assert!(adds_a_method(&implemented));
        assert!(!adds_a_method(&item("run", "run")));
        let detailed = json!({ "label": "run()", "labelDetails": { "detail": " {...}" } });
        assert!(adds_a_method(&detailed));
    }

    #[test]
    fn all_methods_go_into_one_edit_with_their_imports() {
        let text = "package a;\n\nimport java.util.Comparator;\n\n\
                    class ByName implements Comparator<Order>, Supplier<List<Order>> {\n\
                    \x20   private int calls;\n\
                    }\n";
        let body = ClassBody::at(text, text.find("class").unwrap()).unwrap();
        let import_list = json!({
            "range": { "start": position(2, 0), "end": position(2, 0) },
            "newText": "import java.util.List;\n"
        });
        let mut get = item(
            "public List<Order> get() {...}",
            "@Override\n    public List<Order> get() {\n        return List.of();\n    }",
        );
        get["additionalTextEdits"] = json!([import_list]);
        let compare = item(
            "public int compare(Order o1, Order o2) {...}",
            "@Override\npublic int compare(Order o1, Order o2) {\n    return 0;\n}",
        );
        let methods: Vec<Method> = [compare, get]
            .iter()
            .filter_map(|item| Method::from_item(item, text))
            .collect();
        let diagnostic = missing(position(4, 0));
        let action = body
            .action("file:///a/ByName.java", &diagnostic, &methods)
            .unwrap();
        assert_eq!(action["title"], json!("Add unimplemented methods"));
        assert_eq!(action["kind"], json!("quickfix"));
        assert_eq!(action["isPreferred"], json!(true));
        assert_eq!(action["diagnostics"], json!([diagnostic]));
        let edits = action["edit"]["changes"]["file:///a/ByName.java"]
            .as_array()
            .unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0]["newText"], json!("import java.util.List;\n"));
        assert_eq!(edits[1]["range"]["start"], position(6, 0));
        assert_eq!(
            edits[1]["newText"],
            json!(
                "\n    @Override\n    public int compare(Order o1, Order o2) {\n        return 0;\n    }\n\
                 \n    @Override\n    public List<Order> get() {\n        return List.of();\n    }\n"
            )
        );
        assert_eq!(body.action("file:///a/ByName.java", &diagnostic, &[]), None);
    }

    #[test]
    fn an_empty_body_is_indented_like_the_servers_text() {
        let text = "class Task implements Runnable {}\n";
        let body = ClassBody::at(text, 0).unwrap();
        let run = item(
            "public void run() {...}",
            "@Override\npublic void run() {\n  go();$0\n}",
        );
        let methods = vec![Method::from_item(&run, text).unwrap()];
        let action = body.action("file:///Task.java", &missing(position(0, 0)), &methods);
        let edit = &action.unwrap()["edit"]["changes"]["file:///Task.java"][0];
        assert_eq!(edit["range"]["start"], position(0, 32));
        assert_eq!(
            edit["newText"],
            json!("\n  @Override\n  public void run() {\n    go();\n  }\n")
        );
    }
}
