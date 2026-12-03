//! Javadoc for a declaration: type `/**` above a method, a constructor or a
//! type and complete the comment, with a line for each parameter and type
//! parameter, the return value and each exception, as JDTLS offers it.
//!
//! intellij-server has this only as a code action ("Add Javadoc"), so the
//! proxy offers it as a completion right after `/**`, where the `*` starts
//! completion (see [`crate::completion_triggers`]). Zed closes `/*` with
//! ` */` as it is typed, so the line may end with `*/`. The declaration is
//! read from the text below the comment.

use serde_json::{json, Value};

use crate::{
    documents::{offset_at, TypedRange},
    java_files::{own_item, SNIPPET},
    java_source::{code_only, hidden_regions, is_hidden_at, trailing_identifier},
};

const OPENING: &str = "/**";
const CLOSING: &str = "*/";
/// LSP `CompletionItemKind.Snippet`.
const KIND_SNIPPET: u8 = 15;
/// LSP `InsertTextMode.adjustIndentation`: the lines of the comment get
/// the indentation of the line it starts on. The snippet's lines carry
/// only the space before their `*`.
const ADJUST_INDENTATION: u8 = 2;

/// Words that may stand before the type or name of a declaration.
/// `non-sealed` is read as two words.
const MODIFIERS: &[&str] = &[
    "public",
    "protected",
    "private",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "strictfp",
    "default",
    "sealed",
    "non",
];
const TYPE_KEYWORDS: &[&str] = &["class", "interface", "enum", "record"];

/// An empty Javadoc comment being typed, and what it documents.
#[derive(Debug, PartialEq)]
pub struct Javadoc {
    /// From `/**` to the end of its line.
    range: TypedRange,
    tags: Vec<Tag>,
}

#[derive(Debug, PartialEq)]
enum Tag {
    TypeParameter(String),
    Parameter(String),
    Return,
    Throws(String),
}

impl Tag {
    fn text(&self) -> String {
        match self {
            Self::TypeParameter(name) => format!("@param <{name}>"),
            Self::Parameter(name) => format!("@param {name}"),
            Self::Return => "@return".to_string(),
            Self::Throws(exception) => format!("@throws {exception}"),
        }
    }
}

/// The Javadoc comment a completion at `position` starts: the line holds
/// nothing but `/**` before the cursor, and nothing or `*/` after it.
pub fn javadoc_at(text: &str, position: &Value) -> Option<Javadoc> {
    let cursor = offset_at(text, position)?;
    let line_start = text[..cursor].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[cursor..]
        .find('\n')
        .map_or(text.len(), |index| cursor + index);
    let before = &text[line_start..cursor];
    let typed = before.trim_start();
    if typed != OPENING {
        return None;
    }
    let closed = match text[cursor..line_end].trim() {
        "" => false,
        CLOSING => true,
        _ => return None,
    };
    // `/**` inside a block comment is not the start of one.
    if is_hidden_at(&hidden_regions(&text[..line_start]), line_start) {
        return None;
    }
    let below = &text[line_end..];
    // An open comment whose next line goes on with `*` has a body already.
    if !closed && below.trim_start().starts_with('*') {
        return None;
    }
    let line = &text[line_start..line_end];
    let line = line.strip_suffix('\r').unwrap_or(line);
    let start = before.len() - typed.len();
    Some(Javadoc {
        range: TypedRange {
            line: position.get("line")?.as_u64()?,
            start: line[..start].encode_utf16().count() as u64,
            end: line.encode_utf16().count() as u64,
        },
        tags: tags(&header(&code_only(below, &hidden_regions(below)))),
    })
}

impl Javadoc {
    pub fn item(&self) -> Value {
        let mut item = own_item(0, "/** */", KIND_SNIPPET, SNIPPET);
        item["filterText"] = json!(OPENING);
        item["labelDetails"] = json!({ "description": "Javadoc" });
        item["insertTextMode"] = json!(ADJUST_INDENTATION);
        item["textEdit"] = json!({ "range": self.range.to_lsp(), "newText": snippet(&self.tags) });
        item["documentation"] = json!({
            "kind": "markdown",
            "value": format!("```java\n{}\n```", preview(&self.tags)),
        });
        item
    }
}

/// The comment as a snippet: the summary is the first tab stop, the
/// description of each tag the next. Without tags, the cursor ends in the
/// summary.
fn snippet(tags: &[Tag]) -> String {
    if tags.is_empty() {
        return "/**\n * $0\n */".to_string();
    }
    let mut snippet = String::from("/**\n * $1\n *");
    for (index, tag) in tags.iter().enumerate() {
        snippet.push_str(&format!("\n * {} ${}", escaped(&tag.text()), index + 2));
    }
    snippet.push_str("\n */");
    snippet
}

/// The comment as it is inserted, shown next to the item.
fn preview(tags: &[Tag]) -> String {
    let mut preview = String::from("/**\n *");
    if !tags.is_empty() {
        preview.push_str("\n *");
    }
    for tag in tags {
        preview.push_str(&format!("\n * {}", tag.text()));
    }
    preview.push_str("\n */");
    preview
}

/// `text` with what a snippet would read as syntax escaped.
fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '\\' | '$' | '}') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// The header of the declaration `code` starts with, up to its body, its
/// initializer or the end of an enum constant, with annotations left out.
/// Comments and literals of `code` are blanked out.
fn header(code: &str) -> String {
    let mut header = String::new();
    let (mut parentheses, mut angles) = (0usize, 0usize);
    let mut throws = false;
    let mut index = 0;
    while let Some(character) = code[index..].chars().next() {
        if character == '@' {
            if let Some(length) = annotation_length(&code[index..]) {
                header.push(' ');
                index += length;
                continue;
            }
        }
        if !is_word_character(character) && trailing_identifier(&header) == "throws" {
            throws = true;
        }
        match character {
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '<' => angles += 1,
            '>' => angles = angles.saturating_sub(1),
            '{' | '}' | ';' | '=' if parentheses == 0 => break,
            // The end of an enum constant, unless exceptions are listed.
            ',' if parentheses == 0 && angles == 0 && !throws => break,
            _ => {}
        }
        header.push(character);
        index += character.len_utf8();
    }
    header
}

/// The length of the annotation `rest` starts with, its arguments
/// included; `None` for `@interface`, which declares one.
fn annotation_length(rest: &str) -> Option<usize> {
    let after_at = &rest[1..];
    let name_start = after_at.len() - after_at.trim_start().len();
    let name_length = after_at[name_start..]
        .find(|character: char| !(is_word_character(character) || character == '.'))
        .unwrap_or(after_at.len() - name_start);
    let name = &after_at[name_start..name_start + name_length];
    if name.is_empty() || name == "interface" {
        return None;
    }
    let end = 1 + name_start + name_length;
    let after_name = &rest[end..];
    if !after_name.trim_start().starts_with('(') {
        return Some(end);
    }
    let open = end + (after_name.len() - after_name.trim_start().len());
    let mut depth = 0usize;
    for (index, character) in rest[open..].char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + index + 1);
                }
            }
            _ => {}
        }
    }
    // Arguments still being typed run to the end.
    Some(rest.len())
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$')
}

/// The tags for the declaration with `header`: none for a field or an enum
/// constant.
fn tags(header: &str) -> Vec<Tag> {
    let (type_parameters, rest) = after_modifiers(header);
    if let Some(declared) = type_declaration(rest) {
        return declared;
    }
    let Some(open) = rest.find('(') else {
        return Vec::new();
    };
    let before = rest[..open].trim_end();
    let name = trailing_identifier(before);
    if name.is_empty() {
        return Vec::new();
    }
    let return_type = before[..before.len() - name.len()].trim();
    let (parameters, after) = parenthesized(&rest[open..]);
    let mut tags: Vec<Tag> = names_of_type_parameters(type_parameters)
        .chain(parameter_names(parameters).map(Tag::Parameter))
        .collect();
    // No return type: a constructor.
    if !return_type.is_empty() && return_type != "void" {
        tags.push(Tag::Return);
    }
    tags.extend(thrown(after).map(Tag::Throws));
    tags
}

/// `header` without its leading modifiers, and the type parameters of a
/// method that stand among or after them (`<T>`, without the brackets).
fn after_modifiers(header: &str) -> (&str, &str) {
    let mut rest = header.trim_start();
    let mut type_parameters = "";
    loop {
        if rest.starts_with('<') {
            let (inside, after) = bracketed(rest, '<', '>');
            type_parameters = inside;
            rest = after.trim_start();
            continue;
        }
        let word_length = rest
            .find(|character: char| !is_word_character(character))
            .unwrap_or(rest.len());
        let word = &rest[..word_length];
        if !MODIFIERS.contains(&word) {
            return (type_parameters, rest);
        }
        rest = rest[word_length..].trim_start_matches('-').trim_start();
    }
}

/// The tags of a class, an interface, an enum, a record or an annotation
/// type: its type parameters, and the components of a record.
fn type_declaration(rest: &str) -> Option<Vec<Tag>> {
    let rest = rest.strip_prefix('@').unwrap_or(rest).trim_start();
    let keyword = TYPE_KEYWORDS.iter().find(|keyword| {
        rest.strip_prefix(**keyword)
            .is_some_and(|after| after.starts_with(char::is_whitespace))
    })?;
    let after_keyword = rest[keyword.len()..].trim_start();
    let name_length = after_keyword
        .find(|character: char| !is_word_character(character))
        .unwrap_or(after_keyword.len());
    let mut after_name = after_keyword[name_length..].trim_start();
    let mut tags = Vec::new();
    if after_name.starts_with('<') {
        let (inside, after) = bracketed(after_name, '<', '>');
        tags.extend(names_of_type_parameters(inside));
        after_name = after.trim_start();
    }
    if *keyword == "record" && after_name.starts_with('(') {
        let (components, _) = parenthesized(after_name);
        tags.extend(parameter_names(components).map(Tag::Parameter));
    }
    Some(tags)
}

/// The text inside the parentheses `text` starts with, and what follows.
fn parenthesized(text: &str) -> (&str, &str) {
    bracketed(text, '(', ')')
}

/// The text inside the brackets `text` starts with, and what follows them.
/// Brackets that are not closed yet hold the rest of `text`.
fn bracketed(text: &str, open: char, close: char) -> (&str, &str) {
    let mut depth = 0usize;
    for (index, character) in text.char_indices() {
        if character == open {
            depth += 1;
        } else if character == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (&text[open.len_utf8()..index], &text[index + 1..]);
            }
        }
    }
    (&text[open.len_utf8().min(text.len())..], "")
}

/// `text` split at the commas that are not inside brackets.
fn top_level_parts(text: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (index, character) in text.char_indices() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

/// The names in a list of type parameters: `K, V extends Comparable<V>`.
fn names_of_type_parameters(list: &str) -> impl Iterator<Item = Tag> + '_ {
    top_level_parts(list).filter_map(|parameter| {
        let name = parameter.split_whitespace().next()?;
        Some(Tag::TypeParameter(name.to_string()))
    })
}

/// The names in a list of parameters or record components. A part without
/// a type is an argument, not a parameter: the comment then stands above a
/// call. A receiver parameter (`Type this`) is no parameter either.
fn parameter_names(list: &str) -> impl Iterator<Item = String> + '_ {
    top_level_parts(list).filter_map(|parameter| {
        // `String args[]` is an old way to write `String[] args`.
        let parameter = parameter.trim_end_matches(['[', ']', ' ', '\t', '\r', '\n']);
        let name = trailing_identifier(parameter);
        let declared_type = parameter[..parameter.len() - name.len()].trim();
        let is_parameter = !name.is_empty() && !declared_type.is_empty() && name != "this";
        is_parameter.then(|| name.to_string())
    })
}

/// The exceptions of a `throws` clause at the start of `text`.
fn thrown(text: &str) -> impl Iterator<Item = String> + '_ {
    let text = text.trim_start();
    let clause = text
        .strip_prefix("throws")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .unwrap_or("");
    top_level_parts(clause).map(|exception| exception.split_whitespace().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::documents::{position, position_after};

    fn javadoc_after(text: &str, marker: &str) -> Option<Javadoc> {
        javadoc_at(text, &position_after(text, marker))
    }

    /// The tags for the declaration below a comment.
    fn tags_of(declaration: &str) -> Vec<String> {
        let code = code_only(declaration, &hidden_regions(declaration));
        tags(&header(&code)).iter().map(Tag::text).collect()
    }

    #[test]
    fn a_method_gets_its_parameters_return_value_and_exceptions() {
        assert_eq!(
            tags_of(
                "\n    public List<String> find(Map<String, Integer> counts, final int... limits)\n\
                 \x20           throws IOException, java.sql.SQLException {\n"
            ),
            [
                "@param counts",
                "@param limits",
                "@return",
                "@throws IOException",
                "@throws java.sql.SQLException"
            ]
        );
        assert_eq!(tags_of("\n    public String getName() {"), ["@return"]);
        assert_eq!(tags_of("\n    void run();"), Vec::<String>::new());
        assert_eq!(
            tags_of("\n    abstract int[] sizes(String args[]);"),
            ["@param args", "@return"]
        );
    }

    #[test]
    fn generic_methods_and_constructors() {
        assert_eq!(
            tags_of("\npublic static <T extends Comparable<T>, U> T max(T a, U b) {"),
            [
                "@param <T>",
                "@param <U>",
                "@param a",
                "@param b",
                "@return"
            ]
        );
        assert_eq!(
            tags_of("\n    public Customer(String name) throws X {"),
            ["@param name", "@throws X"]
        );
        // A receiver parameter is not documented.
        assert_eq!(tags_of("\nvoid check(Order this, int x) {"), ["@param x"]);
    }

    #[test]
    fn annotations_are_left_out() {
        assert_eq!(
            tags_of(
                "\n    @Query(\"select c from Customer c where c.name = :name\")\n\
                 \x20   @SuppressWarnings({\"a\", \"b\"})\n\
                 \x20   List<Customer> byName(@Param(\"name\") @NonNull String name);"
            ),
            ["@param name", "@return"]
        );
        assert_eq!(
            tags_of("\n@Override\npublic boolean equals(Object other) {"),
            ["@param other", "@return"]
        );
    }

    #[test]
    fn types_get_their_type_parameters_and_record_components() {
        assert_eq!(
            tags_of("\npublic class Box<T> extends Base {"),
            ["@param <T>"]
        );
        assert_eq!(
            tags_of("\npublic sealed interface Shape permits Circle {"),
            Vec::<String>::new()
        );
        assert_eq!(
            tags_of("\npublic record Pair<K, V>(K key, @NonNull V value) implements X {"),
            ["@param <K>", "@param <V>", "@param key", "@param value"]
        );
        assert_eq!(
            tags_of("\npublic non-sealed class Circle {"),
            Vec::<String>::new()
        );
        assert_eq!(
            tags_of("\npublic @interface Marker {"),
            Vec::<String>::new()
        );
        assert_eq!(tags_of("\nenum Color {"), Vec::<String>::new());
    }

    #[test]
    fn fields_constants_and_statements_get_no_tags() {
        assert!(
            tags_of("\n    private final Map<String, Integer> counts = new HashMap<>();")
                .is_empty()
        );
        assert!(tags_of("\n    RED(\"r\", 1),\n    GREEN(\"g\", 2);").is_empty());
        assert!(tags_of("\n    process(order);").is_empty());
        assert!(tags_of("\n}").is_empty());
        assert!(tags_of("").is_empty());
    }

    #[test]
    fn a_declaration_being_typed_still_gets_tags() {
        assert_eq!(
            tags_of("\n    int count(String a, Stri"),
            ["@param a", "@return"]
        );
    }

    #[test]
    fn the_comment_is_found_right_after_its_opening() {
        let text = "class A {\n    /** */\n    void run(int times) {}\n}\n";
        let found = javadoc_after(text, "    /**").unwrap();
        assert_eq!(
            found.range,
            TypedRange {
                line: 1,
                start: 4,
                end: 10
            }
        );
        assert_eq!(found.tags, [Tag::Parameter("times".into())]);
        // Without the closing `*/`.
        let open = "class A {\n    /**\n    String name() { return \"\"; }\n}\n";
        let found = javadoc_after(open, "/**").unwrap();
        assert_eq!(found.range.end, 7);
        assert_eq!(found.tags, [Tag::Return]);
    }

    #[test]
    fn other_places_get_no_javadoc() {
        // Not at the opening, or with text around it.
        assert_eq!(javadoc_after("/* */\nvoid a() {}", "/*"), None);
        assert_eq!(javadoc_after("x = /** */\n", "/**"), None);
        assert_eq!(javadoc_after("/** Text */\n", "/**"), None);
        assert_eq!(javadoc_at("/**\n", &position(0, 2)), None);
        // A comment with a body, and `/**` inside a block comment.
        assert_eq!(
            javadoc_after("/**\n * Runs.\n */\nvoid a() {}", "/**"),
            None
        );
        assert_eq!(javadoc_after("/*\n/**\nvoid a() {}", "\n/**"), None);
        assert_eq!(javadoc_after("// /**\n", "/**"), None);
    }

    #[test]
    fn the_item_replaces_the_line_with_a_snippet() {
        let text = "class A {\n    /** */\n    int add(int a, int b) { return a + b; }\n}\n";
        let item = javadoc_after(text, "/**").unwrap().item();
        assert_eq!(item["label"], json!("/** */"));
        assert_eq!(item["filterText"], json!("/**"));
        assert_eq!(item["insertTextFormat"], json!(SNIPPET));
        assert_eq!(item["insertTextMode"], json!(ADJUST_INDENTATION));
        assert_eq!(
            item["textEdit"],
            json!({
                "range": { "start": position(1, 4), "end": position(1, 10) },
                "newText": "/**\n * $1\n *\n * @param a $2\n * @param b $3\n * @return $4\n */"
            })
        );
        assert_eq!(
            item["documentation"]["value"],
            json!("```java\n/**\n *\n *\n * @param a\n * @param b\n * @return\n */\n```")
        );
    }

    #[test]
    fn a_comment_without_tags_ends_in_the_summary() {
        assert_eq!(snippet(&[]), "/**\n * $0\n */");
        // Names may hold what a snippet reads as syntax.
        assert_eq!(
            snippet(&[Tag::Parameter("a$b".into())]),
            "/**\n * $1\n *\n * @param a\\$b $2\n */"
        );
    }

    #[test]
    fn columns_count_utf16_units() {
        let text = "\u{1F600}/**\n";
        assert_eq!(javadoc_after(text, "/**"), None);
        let text = "class \u{c4} {\n\t/** */\n\tvoid \u{f6}() {}\n}";
        let found = javadoc_after(text, "/**").unwrap();
        assert_eq!((found.range.start, found.range.end), (1, 7));
    }
}
