//! Completion of Spring Data derived query method names
//! (`findByEmailAndActiveTrue`) in repository interfaces.
//!
//! intellij-server checks these names but does not complete them. Where a
//! method name is typed in an interface that extends a `...Repository<Entity,
//! Id>`, the proxy asks the server where the entity is declared and which
//! fields it has (standard `textDocument/definition` and
//! `textDocument/documentSymbol`), and puts the names that continue the
//! typed one in front of the server's own completion items.

use std::{io::Write, ops::Range, thread, time::Duration};

use proxy_common::{contains_subslice, parse_lsp_content};
use serde_json::{json, Map, Value};

use crate::{
    completions::demote_unlikely_types,
    documents::{
        document_uri, is_lifecycle_notification, offset_at, position_at, track, Documents,
        TypedRange,
    },
    http::LspChannel,
    output::Output,
    query_methods::{may_be_query_method, return_type, suggestions, Field},
};

/// Marks the proxy's items in `data`, so their `completionItem/resolve` is
/// answered here: the server does not know them.
const ITEM_MARKER: &str = "javaLspProxySpringData";
const REPOSITORY_TYPE: &str = "Repository<";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ITEMS: usize = 50;
/// LSP `CompletionItemKind.Method` and `InsertTextFormat.PlainText`.
const KIND_METHOD: u8 = 2;
const PLAIN_TEXT: u8 = 1;
/// LSP `SymbolKind.Property` and `SymbolKind.Field`.
const FIELD_SYMBOLS: [u64; 2] = [7, 8];
/// Types of generated return types and the classes to import for them.
const IMPORTS: &[(&str, &str)] = &[
    ("List<", "java.util.List"),
    ("Optional<", "java.util.Optional"),
];

pub struct SpringData<W> {
    channel: LspChannel<W>,
    output: Output,
    documents: Documents,
}

impl<W: Write + Send + 'static> SpringData<W> {
    pub fn new(channel: LspChannel<W>, output: Output) -> Self {
        Self {
            channel,
            output,
            documents: Documents::default(),
        }
    }

    /// Look at an editor message; returns whether the proxy answers it
    /// itself, so the server must not see it.
    pub fn handle(&self, raw: &[u8]) -> bool {
        if contains_subslice(raw, ITEM_MARKER.as_bytes()) && self.resolve_own_item(raw) {
            return true;
        }
        if !may_concern_java_text(raw) {
            return false;
        }
        let Some(message) = parse_lsp_content(raw) else {
            return false;
        };
        let Some(uri) = document_uri(&message).filter(|uri| uri.ends_with(".java")) else {
            return false;
        };
        let method = message.get("method").and_then(Value::as_str);
        if is_lifecycle_notification(method) {
            track(&mut self.documents.lock().unwrap(), uri, &message);
            return false;
        }
        method == Some("textDocument/completion") && self.complete(uri, &message)
    }

    /// Resolving one of the proxy's items adds nothing: answer with the item.
    fn resolve_own_item(&self, raw: &[u8]) -> bool {
        let Some(message) = parse_lsp_content(raw) else {
            return false;
        };
        let is_own = message["method"] == "completionItem/resolve"
            && message
                .pointer(&format!("/params/data/{ITEM_MARKER}"))
                .is_some();
        let Some(id) = message.get("id").filter(|_| is_own) else {
            return false;
        };
        self.output
            .send_value(&json!({ "jsonrpc": "2.0", "id": id, "result": message["params"] }))
    }

    fn complete(&self, uri: &str, message: &Value) -> bool {
        let (Some(id), Some(params)) = (message.get("id"), message.get("params")) else {
            return false;
        };
        let method_name = {
            let documents = self.documents.lock().unwrap();
            documents
                .get(uri)
                .and_then(|text| method_name_at(text, params.get("position")?))
        };
        let Some(method_name) = method_name else {
            return false;
        };
        let (channel, uri, params) = (self.channel.clone(), uri.to_string(), params.clone());
        self.output
            .respond_from_worker("spring-data", id.clone(), move || {
                // The field lookup and the server's own completion do not
                // depend on each other, so they run at the same time.
                let (fields, mut response) = thread::scope(|scope| {
                    let fields = scope.spawn(|| entity_fields(&channel, &uri, &method_name));
                    let response = channel.send_request(
                        "textDocument/completion".into(),
                        params,
                        COMPLETION_TIMEOUT,
                    );
                    (fields.join().unwrap_or_default(), response)
                });
                demote_unlikely_types(&mut response);
                merged(
                    response["result"].take(),
                    method_name.completion_items(&fields),
                )
            })
    }
}

/// Whether a raw editor message may open, change, close or complete in a
/// Java file. Checked before parsing, since most messages do neither.
fn may_concern_java_text(raw: &[u8]) -> bool {
    contains_subslice(raw, b".java\"")
        && (contains_subslice(raw, b"\"textDocument/did")
            || contains_subslice(raw, b"\"textDocument/completion\""))
}

// --- Where a query method name is being typed ---

#[derive(Debug, PartialEq)]
struct MethodName {
    /// The name typed so far, which the chosen item replaces.
    typed: String,
    range: TypedRange,
    /// Whether a return type stands in front of the name; without one the
    /// item brings its own.
    has_return_type: bool,
    /// The repository's entity type and where it is named in the file.
    entity: String,
    entity_position: Value,
    /// For each of [`IMPORTS`], the edit that adds the import if the file
    /// lacks it.
    import_edits: Vec<Option<Value>>,
}

/// The method name ending at `position`, if it is at member level of a
/// repository interface and can start a derived query method.
fn method_name_at(text: &str, position: &Value) -> Option<MethodName> {
    if !text.contains(REPOSITORY_TYPE) {
        return None;
    }
    let cursor = offset_at(text, position)?;
    let hidden = hidden_regions(text);
    let in_hidden_text = |region: &Range<usize>| region.start < cursor && cursor <= region.end;
    if hidden.iter().any(in_hidden_text) {
        return None;
    }
    let code = code_only(text, &hidden);
    let before_cursor = &code[..cursor];
    let body = innermost_open_brace(before_cursor)?;
    let (entity, entity_offset) = repository_entity(&code, body)?;

    let statement = &before_cursor[after_last_boundary(before_cursor)..];
    let typed = trailing_identifier(statement);
    let has_return_type = return_type_in(&statement[..statement.len() - typed.len()])?;
    if !may_be_query_method(typed, has_return_type) {
        return None;
    }
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    Some(MethodName {
        typed: typed.to_string(),
        range: TypedRange::ending_at(position, &text[line_start..cursor], typed)?,
        has_return_type,
        entity: entity.to_string(),
        entity_position: position_at(text, entity_offset),
        import_edits: IMPORTS
            .iter()
            .map(|(_, class)| import_edit(text, class))
            .collect(),
    })
}

/// The comments and the string and character literals of `text`.
fn hidden_regions(text: &str) -> Vec<Range<usize>> {
    let mut regions = Vec::new();
    let mut position = 0;
    while let Some(character) = text[position..].chars().next() {
        let hidden = hidden_length(&text[position..]);
        if hidden == 0 {
            position += character.len_utf8();
        } else {
            regions.push(position..position + hidden);
            position += hidden;
        }
    }
    regions
}

/// `text` with the `hidden` regions replaced by spaces. Offsets and line
/// breaks stay the same, so braces and semicolons that are left are real
/// code.
fn code_only(text: &str, hidden: &[Range<usize>]) -> String {
    let mut code = String::with_capacity(text.len());
    let mut position = 0;
    for region in hidden {
        code.push_str(&text[position..region.start]);
        for character in text[region.clone()].chars() {
            if character == '\n' {
                code.push('\n');
            } else {
                code.extend(std::iter::repeat_n(' ', character.len_utf8()));
            }
        }
        position = region.end;
    }
    code.push_str(&text[position..]);
    code
}

/// The length of the comment or literal `rest` starts with, else 0.
fn hidden_length(rest: &str) -> usize {
    if rest.starts_with("//") {
        return rest.find('\n').unwrap_or(rest.len());
    }
    if let Some(comment) = rest.strip_prefix("/*") {
        return comment.find("*/").map_or(rest.len(), |end| end + 4);
    }
    match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => literal_length(rest, quote),
        _ => 0,
    }
}

/// The length of the literal `rest` starts with. A literal that is still
/// being typed ends with its line.
fn literal_length(rest: &str, quote: char) -> usize {
    let mut escaped = false;
    for (index, character) in rest.char_indices().skip(1) {
        if character == '\n' {
            return index;
        }
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            return index + 1;
        }
    }
    rest.len()
}

fn innermost_open_brace(code: &str) -> Option<usize> {
    let mut open = Vec::new();
    for (index, character) in code.char_indices() {
        match character {
            '{' => open.push(index),
            '}' => {
                open.pop();
            }
            _ => {}
        }
    }
    open.last().copied()
}

/// The offset after the last `;`, `{` or `}` of `code`.
fn after_last_boundary(code: &str) -> usize {
    code.rfind([';', '{', '}']).map_or(0, |index| index + 1)
}

/// The entity of the repository interface whose body opens at `body`: the
/// first type argument of a `...Repository<Entity, Id>` it extends. Returns
/// the simple name and its offset.
fn repository_entity(code: &str, body: usize) -> Option<(&str, usize)> {
    let header_start = after_last_boundary(&code[..body]);
    let header = &code[header_start..body];
    let interface = word_offset(header, "interface")?;
    let extends = interface + word_offset(&header[interface..], "extends")?;
    let repository = extends + header[extends..].find(REPOSITORY_TYPE)?;
    let arguments_start = repository + REPOSITORY_TYPE.len();
    let arguments = &header[arguments_start..];
    let qualified = arguments.trim_start();
    let length = qualified
        .find(|character: char| !is_identifier_character(character) && character != '.')
        .unwrap_or(qualified.len());
    let followed_by_argument_end = qualified[length..].trim_start().starts_with([',', '>']);
    let name = qualified[..length].rsplit('.').next()?;
    let offset =
        header_start + arguments_start + (arguments.len() - qualified.len()) + length - name.len();
    (!name.is_empty() && followed_by_argument_end).then_some((name, offset))
}

/// The offset of `word` where it stands alone between whitespace.
fn word_offset(text: &str, word: &str) -> Option<usize> {
    let stands_alone = |index: &usize| {
        let before = text[..*index].chars().next_back();
        let after = text[index + word.len()..].chars().next();
        before.is_none_or(char::is_whitespace) && after.is_none_or(char::is_whitespace)
    };
    text.match_indices(word)
        .map(|(index, _)| index)
        .find(stands_alone)
}

fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

fn trailing_identifier(text: &str) -> &str {
    let start = text
        .rfind(|character: char| !is_identifier_character(character))
        .map_or(0, |index| {
            index + text[index..].chars().next().map_or(1, char::len_utf8)
        });
    &text[start..]
}

/// Whether `before`, the code between the previous member and a method
/// name, holds a return type; `None` when it holds anything a method
/// declaration in a repository does not start with.
fn return_type_in(before: &str) -> Option<bool> {
    let mut has_type = false;
    for word in before.split_whitespace() {
        let is_type = word
            .chars()
            .all(|character| is_identifier_character(character) || "<>,.?[]&".contains(character));
        let is_marker_annotation = word.starts_with('@') && !word.contains('(');
        if matches!(word, "public" | "abstract") || is_marker_annotation {
            continue;
        }
        if !is_type
            || matches!(
                word,
                "default" | "static" | "private" | "class" | "interface"
            )
        {
            return None;
        }
        has_type = true;
    }
    let balanced = before.matches('<').count() == before.matches('>').count();
    balanced.then_some(has_type)
}

/// The edit that imports `class`, unless the file already does.
fn import_edit(text: &str, class: &str) -> Option<Value> {
    let package = class.rsplit_once('.').map_or("", |(package, _)| package);
    let imported = [format!("import {class};"), format!("import {package}.*;")];
    if imported.iter().any(|import| text.contains(import)) {
        return None;
    }
    let line_starting_with = |start: &str| text.lines().position(|line| line.starts_with(start));
    let (line, new_text) = match (
        line_starting_with("import "),
        line_starting_with("package "),
    ) {
        (Some(line), _) => (line, format!("import {class};\n")),
        (None, Some(line)) => (line + 1, format!("\nimport {class};\n")),
        (None, None) => (0, format!("import {class};\n\n")),
    };
    let position = json!({ "line": line, "character": 0 });
    Some(json!({ "range": { "start": position, "end": position }, "newText": new_text }))
}

// --- The entity's fields, from the server ---

fn entity_fields<W: Write>(
    channel: &LspChannel<W>,
    uri: &str,
    method_name: &MethodName,
) -> Vec<Field> {
    let definition = channel.send_request(
        "textDocument/definition".into(),
        json!({ "textDocument": { "uri": uri }, "position": method_name.entity_position }),
        LOOKUP_TIMEOUT,
    );
    let Some(entity_uri) = definition_uri(&definition["result"]) else {
        return Vec::new();
    };
    let symbols = channel.send_request(
        "textDocument/documentSymbol".into(),
        json!({ "textDocument": { "uri": entity_uri } }),
        LOOKUP_TIMEOUT,
    );
    fields_of(&symbols["result"], &method_name.entity)
}

/// The document of the first definition (a `Location` or `LocationLink`,
/// alone or in a list).
fn definition_uri(result: &Value) -> Option<&str> {
    let first = result.get(0).unwrap_or(result);
    first
        .get("targetUri")
        .or_else(|| first.get("uri"))?
        .as_str()
}

/// The fields of the class `entity` in a hierarchical `documentSymbol`
/// result; of the first class when none has that name.
fn fields_of(symbols: &Value, entity: &str) -> Vec<Field> {
    let Some(classes) = symbols.as_array() else {
        return Vec::new();
    };
    let class = classes
        .iter()
        .find(|class| class["name"] == entity)
        .or_else(|| classes.first());
    let members = class.and_then(|class| class["children"].as_array());
    members
        .map(|members| members.iter().filter_map(field).collect())
        .unwrap_or_default()
}

/// A field symbol; its `detail` is `: Type` or `: Type = initializer`.
/// Constants (names that do not start in lowercase) are not properties.
fn field(symbol: &Value) -> Option<Field> {
    let name = symbol.get("name")?.as_str()?;
    let is_field = symbol["kind"]
        .as_u64()
        .is_some_and(|kind| FIELD_SYMBOLS.contains(&kind));
    if !is_field || !name.starts_with(char::is_lowercase) {
        return None;
    }
    let detail = symbol.get("detail").and_then(Value::as_str).unwrap_or("");
    let type_name = detail.trim_start_matches(':').split(" = ").next()?.trim();
    Some(Field {
        name: name.to_string(),
        type_name: type_name.to_string(),
    })
}

// --- The completion items ---

impl MethodName {
    fn completion_items(&self, fields: &[Field]) -> Vec<Value> {
        suggestions(&self.typed, fields)
            .into_iter()
            .take(MAX_ITEMS)
            .enumerate()
            .map(|(index, suggestion)| {
                self.completion_item(index, &suggestion.name, &suggestion.hint)
            })
            .collect()
    }

    fn completion_item(&self, index: usize, name: &str, hint: &str) -> Value {
        let generated_type =
            (!self.has_return_type).then(|| return_type(name).replace("{}", &self.entity));
        let new_text = match &generated_type {
            Some(generated_type) => format!("{generated_type} {name}"),
            None => name.to_string(),
        };
        let description = generated_type.as_deref().unwrap_or(hint);
        // A space sorts before the server's items.
        let mut item = json!({
            "label": name,
            "kind": KIND_METHOD,
            "filterText": name,
            "sortText": format!(" {index:04}"),
            "insertTextFormat": PLAIN_TEXT,
            "textEdit": { "range": self.range.to_lsp(), "newText": new_text },
            "data": { ITEM_MARKER: true },
        });
        if !description.is_empty() {
            item["labelDetails"] = json!({ "description": description });
        }
        let imports = self.imports_for(generated_type.as_deref().unwrap_or(""));
        if !imports.is_empty() {
            item["additionalTextEdits"] = json!(imports);
        }
        item
    }

    /// The import edits `generated_type` needs.
    fn imports_for(&self, generated_type: &str) -> Vec<&Value> {
        IMPORTS
            .iter()
            .zip(&self.import_edits)
            .filter(|((type_start, _), _)| generated_type.starts_with(type_start))
            .filter_map(|(_, edit)| edit.as_ref())
            .collect()
    }
}

/// The server's completion result (a list, an array of items or nothing)
/// with `items` in front. Always incomplete: the items depend on the typed
/// name, so the editor must ask again as the user types.
fn merged(server_result: Value, mut items: Vec<Value>) -> Value {
    let mut list = match server_result {
        Value::Object(list) => list,
        Value::Array(server_items) => Map::from_iter([("items".to_string(), json!(server_items))]),
        _ => Map::new(),
    };
    if let Some(Value::Array(server_items)) = list.remove("items") {
        items.extend(server_items);
    }
    list.insert("isIncomplete".into(), json!(true));
    list.insert("items".into(), json!(items));
    Value::Object(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::position;

    const REPOSITORY: &str = r#"package dev.example.shop.customer;

import org.springframework.data.jpa.repository.JpaRepository;
import java.util.List;

// A repository { with a brace in a comment
public interface CustomerRepository
        extends JpaRepository<Customer, Long> {

    Optional<Customer> findByEmail(String email);

    exi

    /* derived; query */
    List<Customer> findByNa

    @Query("select c from Customer c where c.name = 'findBy'")
    List<Customer> search(String name);

    default int count() { return findBy; }
}
"#;

    /// The method name for a completion right after `marker` in `text`.
    fn method_name_after(text: &str, marker: &str) -> Option<MethodName> {
        let offset = text.find(marker).unwrap() + marker.len();
        method_name_at(text, &position_at(text, offset))
    }

    fn customer_fields() -> Vec<Field> {
        fields_of(
            &json!([{ "name": "Customer", "kind": 5, "children": [
                { "name": "MAX", "kind": 8, "detail": ": int = 3" },
                { "name": "email", "kind": 7, "detail": ": String" },
                { "name": "active", "kind": 8, "detail": ": boolean = true" },
                { "name": "getEmail", "kind": 6, "detail": "(): String" },
            ] }]),
            "Customer",
        )
    }

    #[test]
    fn code_only_blanks_comments_and_literals_in_place() {
        let text = "a /* {\u{1F600}} */ \"x\\\"}\" // {\nb 'c' \"open\nd";
        let code = code_only(text, &hidden_regions(text));
        assert_eq!(code.len(), text.len());
        assert_eq!(code.matches('\n').count(), 2);
        let words: Vec<&str> = code.split_whitespace().collect();
        assert_eq!(words, ["a", "b", "d"]);
    }

    #[test]
    fn a_name_after_a_return_type_is_found() {
        let found = method_name_after(REPOSITORY, "List<Customer> findByNa").unwrap();
        assert_eq!(found.typed, "findByNa");
        assert!(found.has_return_type);
        assert_eq!(found.entity, "Customer");
        assert_eq!(
            found.range,
            TypedRange {
                line: 14,
                start: 19,
                end: 27
            }
        );
        // The entity is named in the `extends` clause, on line 7.
        assert_eq!(found.entity_position, position(7, 30));
    }

    #[test]
    fn a_bare_name_needs_no_return_type() {
        let found = method_name_after(REPOSITORY, "    exi").unwrap();
        assert_eq!(
            (found.typed.as_str(), found.has_return_type),
            ("exi", false)
        );
        // `List` is imported, `Optional` is not.
        assert_eq!(found.import_edits[0], None);
        assert_eq!(
            found.import_edits[1],
            Some(json!({
                "range": { "start": position(2, 0), "end": position(2, 0) },
                "newText": "import java.util.Optional;\n"
            }))
        );
    }

    #[test]
    fn other_positions_are_left_to_the_server() {
        // A comment, even where a name could follow a return type.
        let commented = REPOSITORY.replace("findByNa", "// findBy");
        assert_eq!(method_name_after(&commented, "// findBy"), None);
        let after_comment = REPOSITORY.replace("findByNa", "// note ");
        assert_eq!(method_name_after(&after_comment, "// note "), None);
        // A return type, parameters, a string, a method body.
        assert_eq!(method_name_after(REPOSITORY, "    Optional<Cus"), None);
        assert_eq!(method_name_after(REPOSITORY, "findByEmail(String em"), None);
        assert_eq!(method_name_after(REPOSITORY, "c.name = 'findBy"), None);
        assert_eq!(method_name_after(REPOSITORY, "return findBy"), None);
        // Not a repository, and not an interface.
        let plain = "interface Names extends Comparable<String> {\n    List<String> findBy\n}";
        assert_eq!(method_name_after(plain, "findBy"), None);
        let class =
            "class Impl extends BaseRepository<Customer, Long> {\n    List<Customer> findBy\n}";
        assert_eq!(method_name_after(class, "findBy"), None);
    }

    #[test]
    fn the_entity_is_taken_from_the_extends_clause() {
        // The interface's own type parameters are not the entity.
        let generic = "interface BaseRepository<T, ID> extends JpaRepository<Customer, ID> {\n    List<T> findBy\n}";
        assert_eq!(
            method_name_after(generic, "findBy").unwrap().entity,
            "Customer"
        );
        let no_extends = "interface CustomerRepository<T> {\n    List<T> findBy\n}";
        assert_eq!(method_name_after(no_extends, "findBy"), None);
        let raw = "interface R extends JpaRepository {\n    List<Customer> findBy\n}";
        assert_eq!(method_name_after(raw, "findBy"), None);
    }

    #[test]
    fn annotations_and_modifiers_may_precede_the_name() {
        let text = "interface R extends CrudRepository<a.b.Order, Long> {\n    @Transactional\n    public void deleteBy\n}";
        let found = method_name_after(text, "deleteBy").unwrap();
        assert!(found.has_return_type);
        assert_eq!(found.entity, "Order");
        assert_eq!(found.entity_position, position(0, 39));
        // An annotation with arguments is a different kind of method.
        let query = "interface R extends CrudRepository<Order, Long> {\n    @Query(\"x\") List<Order> findBy\n}";
        assert_eq!(method_name_after(query, "findBy"), None);
    }

    #[test]
    fn fields_come_from_the_entity_class_symbol() {
        let fields = customer_fields();
        let described: Vec<(&str, &str)> = fields
            .iter()
            .map(|field| (field.name.as_str(), field.type_name.as_str()))
            .collect();
        assert_eq!(described, [("email", "String"), ("active", "boolean")]);
        assert!(fields_of(&Value::Null, "Customer").is_empty());

        assert_eq!(
            definition_uri(&json!([{ "targetUri": "file:///a" }])),
            Some("file:///a")
        );
        assert_eq!(
            definition_uri(&json!({ "uri": "file:///b" })),
            Some("file:///b")
        );
        assert_eq!(definition_uri(&json!([])), None);
    }

    #[test]
    fn items_replace_the_typed_name() {
        let found = method_name_after(REPOSITORY, "List<Customer> findByNa").unwrap();
        assert!(found.completion_items(&customer_fields()).is_empty());

        let found = MethodName {
            typed: "findBy".into(),
            ..found
        };
        let items = found.completion_items(&customer_fields());
        assert_eq!(items[0]["label"], json!("findByEmail"));
        assert_eq!(items[0]["labelDetails"]["description"], json!("String"));
        assert_eq!(items[0]["textEdit"]["newText"], json!("findByEmail"));
        assert_eq!(items[1]["sortText"], json!(" 0001"));
        assert_eq!(items[0]["data"][ITEM_MARKER], json!(true));
        assert_eq!(items[0].get("additionalTextEdits"), None);
    }

    #[test]
    fn a_bare_name_gets_a_return_type_and_its_import() {
        let found = method_name_after(REPOSITORY, "    exi").unwrap();
        let items = found.completion_items(&[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["label"], json!("existsBy"));
        assert_eq!(items[0]["textEdit"]["newText"], json!("boolean existsBy"));
        assert_eq!(items[0].get("additionalTextEdits"), None);

        let first = MethodName {
            typed: "findFirstByEm".into(),
            ..found
        };
        let items = first.completion_items(&customer_fields());
        assert_eq!(
            items[0]["textEdit"]["newText"],
            json!("Optional<Customer> findFirstByEmail")
        );
        assert_eq!(
            items[0]["additionalTextEdits"][0]["newText"],
            json!("import java.util.Optional;\n")
        );
    }

    #[test]
    fn imports_go_where_the_file_has_room() {
        assert_eq!(import_edit("import java.util.*;\n", "java.util.List"), None);
        let after_package = import_edit("package a;\n\ninterface R {}", "java.util.List").unwrap();
        assert_eq!(after_package["range"]["start"], position(1, 0));
        assert_eq!(
            after_package["newText"],
            json!("\nimport java.util.List;\n")
        );
        let at_top = import_edit("interface R {}", "java.util.List").unwrap();
        assert_eq!(at_top["range"]["start"], position(0, 0));
    }

    #[test]
    fn own_items_come_before_the_servers() {
        let ours = vec![json!({ "label": "findByEmail" })];
        let list = merged(
            json!({ "isIncomplete": false, "itemDefaults": { "x": 1 }, "items": [{ "label": "equals" }] }),
            ours.clone(),
        );
        assert_eq!(
            list,
            json!({
                "isIncomplete": true,
                "itemDefaults": { "x": 1 },
                "items": [{ "label": "findByEmail" }, { "label": "equals" }]
            })
        );
        let from_array = merged(json!([{ "label": "equals" }]), ours.clone());
        assert_eq!(from_array["items"].as_array().unwrap().len(), 2);
        // A failed or empty server answer still yields the proxy's items.
        assert_eq!(
            merged(Value::Null, ours)["items"][0]["label"],
            json!("findByEmail")
        );
    }

    #[test]
    fn only_java_text_messages_are_parsed() {
        let completion = br#"{"method":"textDocument/completion","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let hover = br#"{"method":"textDocument/hover","params":{"textDocument":{"uri":"file:///R.java"}}}"#;
        let xml = br#"{"method":"textDocument/completion","params":{"textDocument":{"uri":"file:///pom.xml"}}}"#;
        assert!(may_concern_java_text(completion));
        assert!(!may_concern_java_text(hover));
        assert!(!may_concern_java_text(xml));
    }

    // --- The whole way: editor, proxy, server and back ---

    use crate::{pending::PendingResponses, tcp::connected_streams};
    use proxy_common::{encode_lsp, LspReader};
    use std::{
        net::TcpStream,
        sync::{atomic::AtomicU64, Arc, Mutex},
    };

    const REPOSITORY_URI: &str = "file:///p/CustomerRepository.java";

    /// A [`SpringData`] whose server and editor are the test itself.
    struct Session {
        spring_data: SpringData<TcpStream>,
        server: LspReader<TcpStream>,
        editor: LspReader<TcpStream>,
        pending: Arc<PendingResponses>,
        output: Output,
    }

    impl Session {
        fn start() -> Self {
            let (to_server, server) = connected_streams();
            let (to_editor, editor) = connected_streams();
            let pending = Arc::new(PendingResponses::new());
            let channel = LspChannel {
                writer: Arc::new(Mutex::new(to_server)),
                pending: Arc::clone(&pending),
                counter: Arc::new(AtomicU64::new(1)),
                owned_id_prefix: "test-".into(),
            };
            let output = Output::start_with_writer(to_editor);
            Self {
                spring_data: SpringData::new(channel, output.clone()),
                server: LspReader::new(server),
                editor: LspReader::new(editor),
                pending,
                output,
            }
        }

        /// Whether the proxy answers the editor's `message` itself.
        fn editor_sends(&self, message: Value) -> bool {
            self.spring_data.handle(encode_lsp(&message).as_bytes())
        }

        fn open(&self, text: &str) -> bool {
            self.editor_sends(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": { "textDocument": { "uri": REPOSITORY_URI, "text": text } }
            }))
        }

        fn complete_after(&self, text: &str, marker: &str) -> bool {
            let offset = text.find(marker).unwrap() + marker.len();
            self.editor_sends(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "textDocument/completion",
                "params": {
                    "textDocument": { "uri": REPOSITORY_URI },
                    "position": position_at(text, offset)
                }
            }))
        }

        /// Answer the next request the proxy sends to the server.
        fn server_answers(&mut self, answer: impl Fn(&Value) -> Value) -> String {
            let request = parse_lsp_content(&self.server.read_message().unwrap().unwrap()).unwrap();
            let response =
                json!({ "jsonrpc": "2.0", "id": request["id"], "result": answer(&request) });
            assert!(self.pending.route(&response));
            request["method"].as_str().unwrap().to_string()
        }

        fn editor_receives(&mut self) -> Value {
            parse_lsp_content(&self.editor.read_message().unwrap().unwrap()).unwrap()
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.output.shutdown();
        }
    }

    /// What the server answers to the proxy's three requests.
    fn server_answer(request: &Value) -> Value {
        match request["method"].as_str() {
            Some("textDocument/definition") => {
                assert_eq!(request["params"]["position"], position(7, 30));
                json!([{ "targetUri": "file:///p/Customer.java" }])
            }
            Some("textDocument/documentSymbol") => {
                assert_eq!(
                    request["params"]["textDocument"]["uri"],
                    "file:///p/Customer.java"
                );
                json!([{ "name": "Customer", "kind": 5, "children": [
                    { "name": "email", "kind": 8, "detail": ": String" },
                ] }])
            }
            Some("textDocument/completion") => {
                json!({ "isIncomplete": false, "items": [{ "label": "equals" }] })
            }
            other => panic!("unexpected request {other:?}"),
        }
    }

    #[test]
    fn a_completion_is_answered_with_own_and_server_items() {
        let text = REPOSITORY.replace("findByNa", "findByEm");
        let mut session = Session::start();
        assert!(!session.open(&text));
        assert!(session.complete_after(&text, "List<Customer> findByEm"));

        let mut methods: Vec<String> = (0..3)
            .map(|_| session.server_answers(server_answer))
            .collect();
        methods.sort();
        assert_eq!(
            methods,
            [
                "textDocument/completion",
                "textDocument/definition",
                "textDocument/documentSymbol"
            ]
        );

        let response = session.editor_receives();
        assert_eq!(response["id"], json!(7));
        assert_eq!(response["result"]["isIncomplete"], json!(true));
        let labels: Vec<&Value> = response["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| &item["label"])
            .collect();
        assert_eq!(labels, ["findByEmail", "equals"]);
    }

    #[test]
    fn the_server_failing_still_yields_the_starters() {
        let text = REPOSITORY.replace("findByNa", "fin");
        let mut session = Session::start();
        session.open(&text);
        assert!(session.complete_after(&text, "List<Customer> fin"));
        // Null stands for an error or a timeout: there is no result.
        for _ in 0..2 {
            session.server_answers(|_| Value::Null);
        }
        let response = session.editor_receives();
        assert_eq!(response["result"]["items"][0]["label"], json!("findBy"));
    }

    #[test]
    fn other_completions_and_unknown_files_go_to_the_server() {
        let session = Session::start();
        assert!(!session.complete_after(REPOSITORY, "List<Customer> findByNa"));
        session.open(REPOSITORY);
        assert!(!session.complete_after(REPOSITORY, "    Optional<Cus"));
        assert!(session.complete_after(REPOSITORY, "List<Customer> findByNa"));
    }

    #[test]
    fn own_items_are_resolved_by_the_proxy() {
        let mut session = Session::start();
        let item = json!({ "label": "findByEmail", "data": { ITEM_MARKER: true } });
        assert!(session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 9, "method": "completionItem/resolve", "params": item
        })));
        assert_eq!(
            session.editor_receives(),
            json!({ "jsonrpc": "2.0", "id": 9, "result": item })
        );
        // The server's items are its own, whatever they mention.
        assert!(!session.editor_sends(json!({
            "jsonrpc": "2.0", "id": 10, "method": "completionItem/resolve",
            "params": { "label": ITEM_MARKER, "data": 3 }
        })));
    }

    #[test]
    fn a_file_that_mentions_the_marker_is_still_tracked() {
        let text = REPOSITORY.replace("A repository", ITEM_MARKER);
        let session = Session::start();
        assert!(!session.open(&text));
        assert!(session.complete_after(&text, "List<Customer> findByNa"));
    }
}
