//! Completion of Spring Data derived query method names
//! (`findByEmailAndActiveTrue`) in repository interfaces.
//!
//! intellij-server checks these names but does not complete them. Where a
//! method name is typed in an interface that extends a `...Repository<Entity,
//! Id>`, the proxy asks the server where the entity is declared and which
//! fields it has (standard `textDocument/definition` and
//! `textDocument/documentSymbol`) and offers the names that continue the
//! typed one ([`crate::java_files`] adds them to the server's items).

use std::{io::Write, time::Duration};

use serde_json::{json, Value};

use crate::{
    document_symbols,
    documents::{offset_at, position_at, TypedRange},
    java_files::{own_item, PLAIN_TEXT},
    java_source::{
        after_last_boundary, code_only, hidden_regions, imports_edit, is_hidden_at,
        is_identifier_character, trailing_identifier,
    },
    query_methods::{may_be_query_method, return_type, suggestions, Field},
};
use proxy_common::side_channel::LspChannel;

const REPOSITORY_TYPE: &str = "Repository<";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ITEMS: usize = 50;
/// LSP `CompletionItemKind.Method`.
const KIND_METHOD: u8 = 2;
/// Types of generated return types and the classes to import for them.
const IMPORTS: &[(&str, &str)] = &[
    ("List<", "java.util.List"),
    ("Optional<", "java.util.Optional"),
];

// --- Where a query method name is being typed ---

#[derive(Debug, PartialEq)]
pub struct MethodName {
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
pub fn method_name_at(text: &str, position: &Value) -> Option<MethodName> {
    if !text.contains(REPOSITORY_TYPE) {
        return None;
    }
    let cursor = offset_at(text, position)?;
    let hidden = hidden_regions(text);
    if is_hidden_at(&hidden, cursor) {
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
            .map(|(_, class)| imports_edit(text, &[class]))
            .collect(),
    })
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
    let members = class.map(document_symbols::children).unwrap_or_default();
    members.iter().filter_map(field).collect()
}

/// A field of the entity. Constants (names that do not start in lowercase)
/// are not properties.
fn field(symbol: &Value) -> Option<Field> {
    let name = document_symbols::name(symbol)?;
    let is_field = matches!(
        document_symbols::kind(symbol),
        Some(document_symbols::PROPERTY | document_symbols::FIELD)
    );
    if !is_field || !name.starts_with(char::is_lowercase) {
        return None;
    }
    Some(Field {
        name: name.to_string(),
        type_name: document_symbols::declared_type(symbol).to_string(),
    })
}

// --- The completion items ---

impl MethodName {
    /// The completion items for this name in the repository at `uri`.
    pub fn items<W: Write>(&self, channel: &LspChannel<W>, uri: &str) -> Vec<Value> {
        self.completion_items(&entity_fields(channel, uri, self))
    }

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
        let mut item = own_item(index, name, KIND_METHOD, PLAIN_TEXT);
        item["textEdit"] = json!({ "range": self.range.to_lsp(), "newText": new_text });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{position, position_after};

    pub(crate) const REPOSITORY: &str = r#"package dev.example.shop.customer;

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
        method_name_at(text, &position_after(text, marker))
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
}
